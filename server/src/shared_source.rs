// Vendored from the MIT-licensed rustysync Starsync port (poland4000); see NOTICE.md.
// Upstream: crates/starsync-server/src/shared_source.rs
//! The single-fetch source: the member who passes a link on reads it from
//! the site once (port of `packages/server/lib/src/shared_source.dart`,
//! SRV-17; see `docs/ARCHITECTURE.md` "Relay" -> "Read once").
//!
//! Per track, one [`RelayBuffer`] filled by one sequential upstream reader
//! ([`LocalRelayFeed`] over [`ResumingBytes`]) serves two readers: this
//! app's own player, through a loopback HTTP endpoint ([`SharedSource::player_url`]),
//! and the server's pulls ([`SharedSource::upload`], handed to a relay's
//! [`starsync_core::relay::RelaySource`]). The two are kept within one
//! window ([`RelayBuffer`]'s `together`): both readers use the viewer names
//! [`PLAYER_VIEWER`] and [`UPLOAD_VIEWER`]. Byte tracks only: a page with
//! pieces tracks (HLS/DASH) keeps the two fetches.
//!
//! # URL lifetime / re-resolve on 403/410/412
//!
//! Like the Dart reference, this module does not resolve URLs itself. The
//! [`RelayMedia`] passed in (normally [`starsync_core::link_probe::PageRelayMedia`])
//! owns the format URLs and resolves the page again once on 403/410/412
//! from any track; its tracks' sizes and reads hook that refresh. Here
//! [`retryable_upstream`] keeps Dart's classification: 403/410 are final
//! (left to the page's reader and the buffer's own pull backoff), while
//! 412/429/5xx, cut/timed-out connections and short reads are retried by
//! [`ResumingBytes`]. The loopback endpoint and the upload share the same
//! media object, so both see a refreshed generation.
//!
//! # Concurrency model (Dart single isolate -> tokio)
//!
//! [`SharedSource`] is a handle over [`SharedInner`] (`parking_lot::Mutex`
//! for metadata, never held across `.await`). `open` is cached in a
//! `tokio::sync::Mutex` (one opener, all callers share its result, as Dart
//! caches `_opening`). The loopback endpoint is a raw `TcpListener` on
//! `127.0.0.1:0` writing HTTP/1.1 answers itself: its response shape
//! mirrors `writeRelayRange` (status line, `date`, the resolution's
//! headers, computed `content-length`, `connection: close`, headers within
//! [`RelayConstants::RELAY_HEADER_WAIT_MS`] while the first body bytes are
//! awaited). [`crate::relay_routes::write_relay_range`] implements the
//! same byte-answer code for the server's `/r/` routes; this file stays
//! self-contained so the two can be reconciled (or the writer shared) in
//! the integration pass.
//!
//! # Interface assumptions (integration seams)
//!
//! - Core (`starsync_core::relay`): [`RelayBytes`], [`RelayMedia`],
//!   [`RelayTrack`], [`RelayError`], `RelayByteStream`,
//!   [`relay_budgets_with`] and [`mpv_edl`];
//!   [`starsync_core::range::resolve_media_request`] with `MediaGate::Ok`
//!   and filename `"track"`; [`RelayConstants`] budgets and
//!   `RELAY_HEADER_WAIT_MS`.
//! - Server (`crate::relay_buffer`): [`RelayBuffer`] /
//!   [`RelayBufferOptions`] (`together` pair), [`LocalRelayFeed`],
//!   [`TrackBuffer`], [`RelayFeed`], [`RelayRead`], [`RelayReadError`],
//!   [`RelayEnded`].
//! - Desktop wiring (`crates/starsync-desktop/src/session/relay_feeder.rs`,
//!   the folded `shared_links.dart`): constructs
//!   [`SharedSource::from_arc`], calls [`SharedSource::open`] /
//!   [`SharedSource::start`], hands [`SharedSource::player_url`] to the
//!   player and `RelaySource::new(url, source.upload())` to the relay, and
//!   closes with [`SharedSource::close`] (disposing the buffers/endpoint
//!   and the media). Closing the [`SharedUpload`] leaves the shared source
//!   open for the player.

use std::fmt;
use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use bytes::Bytes;
use futures_util::future::join_all;
use futures_util::stream::{self, StreamExt};
use indexmap::IndexMap;
use parking_lot::Mutex;
use percent_encoding::percent_decode_str;
use rand::Rng;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::tcp::OwnedReadHalf;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Mutex as AsyncMutex, watch};
use tokio::task::JoinHandle;
use url::Url;

use starsync_core::constants::RelayConstants;
use starsync_core::logging::create_logger;
use starsync_core::range::{MediaGate, resolve_media_request};
use starsync_core::relay::{
    RelayByteStream, RelayBytes, RelayError, RelayMedia, RelayTrack, mpv_edl, relay_budgets_with,
    retryable_upstream as core_retryable_upstream,
};

use crate::relay_buffer::{
    LocalRelayFeed, RelayBuffer, RelayBufferOptions, RelayEnded, RelayFeed, RelayRead,
    RelayReadError, TrackBuffer,
};

/// The two readers' names in each track's [`RelayBuffer`] (Dart
/// `SharedSource.playerViewer`, `uploadViewer`).
pub const PLAYER_VIEWER: &str = "player";
/// See [`PLAYER_VIEWER`].
pub const UPLOAD_VIEWER: &str = "upload";

/// A backoff schedule by failed attempt (`0`-based), in Dart
/// `Duration Function(int attempt)`.
pub type Backoff = Arc<dyn Fn(u32) -> Duration + Send + Sync>;

const SEGMENTED_UNSUPPORTED: &str = "a segmented stream (HLS/DASH) is not shared";
const DEFAULT_GIVE_UP: Duration = Duration::from_secs(60);
const DEFAULT_STALL: Duration = Duration::from_secs(20);
const MAX_REQUEST_HEAD: usize = 64 * 1024;

fn log_fine(message: impl Into<String>) {
    create_logger("relay").fine(message);
}

fn log_info(message: impl Into<String>) {
    create_logger("relay").info(message);
}

// -------------------------------------------------------------- retry rules

/// Upstream errors worth another try after a pause: a cut connection, a
/// timeout, a 5xx, and the refusals a CDN gives a client it thinks is too
/// busy (412, 429). 403/410 (an expired URL) is the page's job
/// ([`starsync_core::link_probe::PageRelayMedia`] resolves again once);
/// anything else is final.
///
/// Mirrors `retryableUpstream` in `shared_source.dart`; the core
/// classification is reused and tokio's timeout error is added for the
/// Dart `TimeoutException` case.
pub fn retryable_upstream(err: &RelayError) -> bool {
    if core_retryable_upstream(err) {
        return true;
    }
    err.downcast_ref::<tokio::time::error::Elapsed>().is_some()
}

/// 0.5 s doubling to 8 s, with up to 25% jitter (Dart
/// `ResumingBytes.defaultBackoff`: `min(8000, 500 * (1 << min(attempt, 4)))`
/// plus `0..=ms/4`).
pub fn default_backoff(attempt: u32) -> Duration {
    let ms = (500u64 << attempt.min(4)).min(RelayConstants::RELAY_RETRY_MAX_MS);
    let jitter = rand::thread_rng().gen_range(0..=(ms / 4));
    Duration::from_millis(ms + jitter)
}

// ------------------------------------------------------------------- errors

/// A media a [`SharedSource`] cannot share (a pieces track): the caller
/// keeps the player and the relay on their own fetches.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SharedSourceUnsupported(pub String);

impl SharedSourceUnsupported {
    pub fn new(reason: impl Into<String>) -> Self {
        Self(reason.into())
    }
}

impl fmt::Display for SharedSourceUnsupported {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for SharedSourceUnsupported {}

#[derive(Debug)]
struct MessageError(String);

impl fmt::Display for MessageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for MessageError {}

/// An error opening a [`SharedSource`] or waiting for its track sizes. It
/// is clone-able (the result is cached and handed to every caller, as
/// Dart's `_opening` future and `_ready` completer), and keeps the original
/// boxed error for [`downcast_ref`](SharedSourceError::downcast_ref).
#[derive(Clone)]
pub struct SharedSourceError {
    err: Arc<RelayError>,
}

impl SharedSourceError {
    /// Wraps any error value.
    pub fn new<E: std::error::Error + Send + Sync + 'static>(err: E) -> Self {
        let boxed: RelayError = Box::new(err);
        Self {
            err: Arc::new(boxed),
        }
    }

    /// Wraps an already-boxed relay error.
    pub fn from_relay(err: RelayError) -> Self {
        Self { err: Arc::new(err) }
    }

    /// A plain message error.
    pub fn message(message: impl Into<String>) -> Self {
        Self::new(MessageError(message.into()))
    }

    /// Downcasts the wrapped error (`SharedSourceUnsupported`, `RelayEnded`,
    /// `UpstreamHttpException`, ...).
    pub fn downcast_ref<T: std::error::Error + 'static>(&self) -> Option<&T> {
        let err: &RelayError = self.err.as_ref();
        err.downcast_ref::<T>()
    }
}

impl fmt::Display for SharedSourceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", &**self.err)
    }
}

impl fmt::Debug for SharedSourceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}", &**self.err)
    }
}

impl std::error::Error for SharedSourceError {}

impl From<RelayError> for SharedSourceError {
    fn from(err: RelayError) -> Self {
        Self::from_relay(err)
    }
}

impl From<RelayEnded> for SharedSourceError {
    fn from(err: RelayEnded) -> Self {
        Self::new(err)
    }
}

impl From<SharedSourceUnsupported> for SharedSourceError {
    fn from(err: SharedSourceUnsupported) -> Self {
        Self::new(err)
    }
}

impl From<io::Error> for SharedSourceError {
    fn from(err: io::Error) -> Self {
        Self::new(err)
    }
}

// ------------------------------------------------------------ ResumingBytes

/// [`RelayBytes`] read with resume: a read that breaks goes on from the
/// byte it reached. After a cut that brought bytes it goes on after 100 ms;
/// after an answer without a byte (a refusal, a dead connection) after
/// `backoff` (attempt n, reset by any byte). A read that brings nothing for
/// `stall` is cut and resumed the same way. It fails only on a final error
/// or after `give_up` without a byte. Dropping the stream (cancelling)
/// stops it at once, also during a pause.
pub struct ResumingBytes {
    inner: Arc<dyn RelayBytes>,
    backoff: Backoff,
    give_up: Duration,
    stall: Duration,
    retries: Arc<AtomicU64>,
    bytes_in: Arc<AtomicU64>,
}

impl ResumingBytes {
    /// Wraps `inner` with the Dart defaults: [`default_backoff`], 60 s
    /// without a byte before giving up, 20 s of silence before a stall is
    /// cut and resumed.
    pub fn new<B: RelayBytes + 'static>(inner: B) -> Self {
        let inner: Arc<dyn RelayBytes> = Arc::new(inner);
        Self::from_arc(inner)
    }

    /// Wraps an already-shared byte source (e.g. a [`RelayTrack::bytes`]).
    pub fn from_arc(inner: Arc<dyn RelayBytes>) -> Self {
        Self {
            inner,
            backoff: Arc::new(default_backoff),
            give_up: DEFAULT_GIVE_UP,
            stall: DEFAULT_STALL,
            retries: Arc::new(AtomicU64::new(0)),
            bytes_in: Arc::new(AtomicU64::new(0)),
        }
    }

    /// Sets the backoff schedule by failed attempt.
    pub fn with_backoff<F>(self, backoff: F) -> Self
    where
        F: Fn(u32) -> Duration + Send + Sync + 'static,
    {
        let backoff: Backoff = Arc::new(backoff);
        self.with_backoff_arc(backoff)
    }

    /// Sets a shared backoff schedule.
    pub fn with_backoff_arc(mut self, backoff: Backoff) -> Self {
        self.backoff = backoff;
        self
    }

    /// How long the read may go without a byte before failing.
    pub fn with_give_up(mut self, give_up: Duration) -> Self {
        self.give_up = give_up;
        self
    }

    /// How long a single upstream read may bring nothing before it is cut
    /// and resumed.
    pub fn with_stall(mut self, stall: Duration) -> Self {
        self.stall = stall;
        self
    }

    /// Resumes so far, for logs and tests.
    pub fn retries(&self) -> u64 {
        self.retries.load(Ordering::Relaxed)
    }

    /// Bytes read from the inner upstream, for logs and tests.
    pub fn bytes_in(&self) -> u64 {
        self.bytes_in.load(Ordering::Relaxed)
    }
}

#[derive(Clone)]
struct ResumeContext {
    inner: Arc<dyn RelayBytes>,
    backoff: Backoff,
    give_up: Duration,
    stall: Duration,
    retries: Arc<AtomicU64>,
    bytes_in: Arc<AtomicU64>,
}

struct ResumeReadState {
    pos: u64,
    end: u64,
    attempt: u32,
    last_byte: Option<Instant>,
    got: u64,
    current: Option<RelayByteStream>,
    done: bool,
}

enum ResumeItem {
    Chunk(Bytes),
    Error(RelayError),
}

#[async_trait]
impl RelayBytes for ResumingBytes {
    async fn size(&self) -> Result<u64, RelayError> {
        let mut attempt = 0u32;
        let since = Instant::now();
        loop {
            match self.inner.size().await {
                Ok(n) => return Ok(n),
                Err(e) => {
                    if !retryable_upstream(&e) || since.elapsed() > self.give_up {
                        return Err(e);
                    }
                    self.retries.fetch_add(1, Ordering::Relaxed);
                    let wait = (self.backoff.as_ref())(attempt);
                    attempt = attempt.saturating_add(1);
                    tokio::time::sleep(wait).await;
                }
            }
        }
    }

    fn read(&self, start: u64, end: u64) -> RelayByteStream {
        let ctx = ResumeContext {
            inner: Arc::clone(&self.inner),
            backoff: Arc::clone(&self.backoff),
            give_up: self.give_up,
            stall: self.stall,
            retries: Arc::clone(&self.retries),
            bytes_in: Arc::clone(&self.bytes_in),
        };
        let initial = ResumeReadState {
            pos: start,
            end,
            attempt: 0,
            last_byte: None,
            got: 0,
            current: None,
            done: false,
        };
        let stream: RelayByteStream = stream::unfold(initial, move |mut st| {
            let ctx = ctx.clone();
            async move {
                loop {
                    if st.done {
                        return None;
                    }
                    if st.pos > st.end {
                        return None;
                    }
                    if st.current.is_none() {
                        if st.last_byte.is_none() {
                            st.last_byte = Some(Instant::now());
                        }
                        st.current = Some(ctx.inner.read(st.pos, st.end));
                        st.got = 0;
                    }
                    let next = {
                        let cur = st.current.as_mut().expect("current upstream read");
                        tokio::time::timeout(ctx.stall, cur.next()).await
                    };
                    let item = match next {
                        Ok(Some(Ok(chunk))) if !chunk.is_empty() => ResumeItem::Chunk(chunk),
                        Ok(Some(Err(e))) => {
                            st.current = None;
                            ResumeItem::Error(e)
                        }
                        Ok(None) | Ok(Some(Ok(_))) => {
                            // The requested range is still incomplete. A short
                            // response must use the same retry budget as a reset.
                            st.current = None;
                            ResumeItem::Error(Box::new(io::Error::new(
                                io::ErrorKind::UnexpectedEof,
                                "upstream ended before the requested range",
                            )))
                        }
                        Err(_) => {
                            st.current = None;
                            let e: RelayError = Box::new(io::Error::new(
                                io::ErrorKind::TimedOut,
                                "upstream sent nothing",
                            ));
                            ResumeItem::Error(e)
                        }
                    };
                    match item {
                        ResumeItem::Chunk(chunk) => {
                            let n = chunk.len() as u64;
                            st.pos = st.pos.saturating_add(n);
                            st.got = st.got.saturating_add(n);
                            ctx.bytes_in.fetch_add(n, Ordering::Relaxed);
                            st.last_byte = Some(Instant::now());
                            return Some((Ok(chunk), st));
                        }
                        ResumeItem::Error(e) => {
                            if !retryable_upstream(&e)
                                || st
                                    .last_byte
                                    .is_some_and(|last| last.elapsed() > ctx.give_up)
                            {
                                st.done = true;
                                return Some((Err(e), st));
                            }
                            // A cut after some bytes goes on almost at once
                            // (what mpv's reconnect does); an answer without
                            // a byte backs off, doubling.
                            let wait = if st.got > 0 {
                                st.attempt = 0;
                                Duration::from_millis(100)
                            } else {
                                let wait = (ctx.backoff.as_ref())(st.attempt);
                                st.attempt = st.attempt.saturating_add(1);
                                wait
                            };
                            ctx.retries.fetch_add(1, Ordering::Relaxed);
                            log_fine(format!(
                                "upstream read broke at {} ({}); again in {} ms",
                                st.pos,
                                e,
                                wait.as_millis()
                            ));
                            tokio::time::sleep(wait).await;
                            st.got = 0;
                            continue;
                        }
                    }
                }
            }
        })
        .boxed();
        stream
    }

    async fn close(&self) -> Result<(), RelayError> {
        self.inner.close().await
    }
}

// ------------------------------------------------------------- SharedSource

/// One track of a [`SharedSource`]: its buffer and its single upstream
/// reader.
#[derive(Clone)]
pub struct SharedTrack {
    pub kind: String,
    pub size: u64,
    pub buffer: RelayBuffer,
    pub feed: Arc<LocalRelayFeed>,
    pub upstream: Arc<ResumingBytes>,
}

#[derive(Clone)]
enum ReadyState {
    Pending,
    Ready,
    Failed(SharedSourceError),
}

struct State {
    closed: bool,
    port: Option<u16>,
    upstream: Vec<RelayTrack>,
    tracks: Vec<SharedTrack>,
    accept_task: Option<JoinHandle<()>>,
    conn_tasks: Vec<JoinHandle<()>>,
    size_task: Option<JoinHandle<()>>,
}

struct SharedInner {
    media: Arc<dyn RelayMedia>,
    ahead: u64,
    back: u64,
    backoff: Option<Backoff>,
    wait_limit: Duration,
    secret: String,
    state: Mutex<State>,
    opening: AsyncMutex<Option<Result<(), SharedSourceError>>>,
    ready_tx: watch::Sender<ReadyState>,
}

impl SharedInner {
    fn mark_ready_ok(&self) {
        let _ = self.ready_tx.send_if_modified(|state| match state {
            ReadyState::Pending => {
                *state = ReadyState::Ready;
                true
            }
            _ => false,
        });
    }

    fn mark_ready_failed(&self, err: SharedSourceError) {
        let _ = self.ready_tx.send_if_modified(|state| match state {
            ReadyState::Pending => {
                *state = ReadyState::Failed(err.clone());
                true
            }
            _ => false,
        });
    }

    fn is_closed(&self) -> bool {
        self.state.lock().closed
    }
}

/// A media read from upstream once and served to this app's player and to
/// the relay.
///
/// [`open`](SharedSource::open) opens it (a page's tracks, the loopback
/// endpoint) and starts reading the tracks' sizes;
/// [`ready`](SharedSource::ready) completes with them. The player can open
/// [`player_url`](SharedSource::player_url) right after `open`: the
/// endpoint waits for the sizes. Nothing is read upstream while neither
/// reader asks.
pub struct SharedSource {
    inner: Arc<SharedInner>,
}

impl SharedSource {
    /// The two readers' names in each track's [`RelayBuffer`] (Dart
    /// `SharedSource.playerViewer`, `uploadViewer`).
    pub const PLAYER_VIEWER: &'static str = "player";
    /// See [`PLAYER_VIEWER`].
    pub const UPLOAD_VIEWER: &'static str = "upload";

    /// The local buffer's budgets (all tracks together, split by size like
    /// the server's, [`relay_budgets_with`]) default to
    /// [`RelayConstants::SHARED_AHEAD_BYTES`] /
    /// [`RelayConstants::SHARED_BACK_BYTES`]. They only have to hold what
    /// the player and the upload have not both read yet: they read within
    /// `ahead` of each other (`together`).
    pub fn new<M: RelayMedia + 'static>(media: M) -> Self {
        Self::from_arc(Arc::new(media))
    }

    /// [`SharedSource::new`] over an already-shared media.
    pub fn from_arc(media: Arc<dyn RelayMedia>) -> Self {
        let (ready_tx, _ready_rx) = watch::channel(ReadyState::Pending);
        Self {
            inner: Arc::new(SharedInner {
                media,
                ahead: RelayConstants::SHARED_AHEAD_BYTES as u64,
                back: RelayConstants::SHARED_BACK_BYTES as u64,
                backoff: None,
                wait_limit: Duration::from_secs(RelayConstants::RELAY_WAIT_SECS),
                secret: generate_secret(),
                state: Mutex::new(State {
                    closed: false,
                    port: None,
                    upstream: Vec::new(),
                    tracks: Vec::new(),
                    accept_task: None,
                    conn_tasks: Vec::new(),
                    size_task: None,
                }),
                opening: AsyncMutex::new(None),
                ready_tx,
            }),
        }
    }

    fn inner_mut(&mut self) -> &mut SharedInner {
        Arc::get_mut(&mut self.inner).expect("SharedSource not shared yet")
    }

    /// Sets the read-ahead budget for all tracks (Dart constructor `ahead`).
    pub fn with_ahead(mut self, ahead: u64) -> Self {
        self.inner_mut().ahead = ahead;
        self
    }

    /// Sets the keep-behind budget for all tracks (Dart `back`).
    pub fn with_back(mut self, back: u64) -> Self {
        self.inner_mut().back = back;
        self
    }

    /// Sets the upstream retry backoff (`None` in Dart: [`default_backoff`]).
    pub fn with_backoff<F>(mut self, backoff: F) -> Self
    where
        F: Fn(u32) -> Duration + Send + Sync + 'static,
    {
        let backoff: Backoff = Arc::new(backoff);
        self.inner_mut().backoff = Some(backoff);
        self
    }

    /// A read waiting for missing bytes gives up after this (Dart
    /// `waitLimit`, default `RelayConstants::RELAY_WAIT_SECS`).
    pub fn with_wait_limit(mut self, wait_limit: Duration) -> Self {
        self.inner_mut().wait_limit = wait_limit;
        self
    }

    /// The tracks, once [`ready`](SharedSource::ready).
    pub fn tracks(&self) -> Vec<SharedTrack> {
        self.inner.state.lock().tracks.clone()
    }

    /// Track `index`, once ready.
    pub fn track(&self, index: usize) -> Option<SharedTrack> {
        self.inner.state.lock().tracks.get(index).cloned()
    }

    /// Whether [`close`](SharedSource::close) has run.
    pub fn is_closed(&self) -> bool {
        self.inner.is_closed()
    }

    /// Opens the media and binds the loopback endpoint; the sizes are read
    /// meanwhile ([`ready`](SharedSource::ready)). Fails with
    /// [`SharedSourceUnsupported`] for a media with pieces tracks, or with
    /// why the media cannot be opened.
    pub async fn open(&self) -> Result<(), SharedSourceError> {
        open_source(&self.inner).await
    }

    /// Completes once every track's size is known; fails with why it could
    /// not be read.
    pub async fn ready(&self) -> Result<(), SharedSourceError> {
        wait_ready(self.inner.as_ref()).await
    }

    /// [`open`](SharedSource::open), then [`ready`](SharedSource::ready).
    pub async fn start(&self) -> Result<(), SharedSourceError> {
        self.open().await?;
        self.ready().await
    }

    /// What this app's own player opens (after `open`): one loopback URL,
    /// or an mpv EDL of one per track. No headers: the site's stay in this
    /// process.
    pub fn player_url(&self) -> Result<String, SharedSourceError> {
        let st = self.inner.state.lock();
        let Some(port) = st.port else {
            return Err(SharedSourceError::message("shared source not open"));
        };
        Ok(player_url_string(
            port,
            &self.inner.secret,
            st.upstream.len(),
        ))
    }

    /// What [`starsync_core::relay::RelaySource`] serves: the same buffers,
    /// read as the viewer [`UPLOAD_VIEWER`]. Closing it leaves the shared
    /// source open (the player may still read it).
    pub fn upload(&self) -> SharedUpload {
        SharedUpload {
            inner: Arc::clone(&self.inner),
        }
    }

    /// Upstream reads resumed so far, all tracks (for logs and tests).
    pub fn resumes(&self) -> u64 {
        let st = self.inner.state.lock();
        st.tracks.iter().map(|t| t.upstream.retries()).sum()
    }

    /// Bytes read upstream so far, all tracks.
    pub fn bytes_in(&self) -> u64 {
        let st = self.inner.state.lock();
        st.tracks.iter().map(|t| t.upstream.bytes_in()).sum()
    }

    /// Bytes the local buffers hold now.
    pub fn cached_bytes(&self) -> u64 {
        let st = self.inner.state.lock();
        st.tracks.iter().map(|t| t.buffer.cached_bytes()).sum()
    }

    /// Closes the loopback endpoint, disposes every buffer (open reads end
    /// plainly with [`RelayEnded`]), closes the upstream readers and the
    /// media. Idempotent; a second call returns at once.
    pub async fn close(&self) {
        let inner = &self.inner;
        let (accept_task, conn_tasks, size_task, tracks) = {
            let mut st = inner.state.lock();
            if st.closed {
                return;
            }
            st.closed = true;
            let _ = inner.ready_tx.send_if_modified(|state| match state {
                ReadyState::Pending => {
                    *state = ReadyState::Failed(SharedSourceError::from(RelayEnded));
                    true
                }
                _ => false,
            });
            (
                st.accept_task.take(),
                std::mem::take(&mut st.conn_tasks),
                st.size_task.take(),
                st.tracks.clone(),
            )
        };
        if let Some(handle) = accept_task {
            handle.abort();
            let _ = handle.await;
        }
        for handle in &conn_tasks {
            handle.abort();
        }
        for handle in conn_tasks {
            let _ = handle.await;
        }
        if let Some(handle) = size_task {
            handle.abort();
            let _ = handle.await;
        }
        for track in &tracks {
            track.buffer.dispose();
            track.feed.close().await;
        }
        if !tracks.is_empty() {
            let bytes: u64 = tracks.iter().map(|t| t.upstream.bytes_in()).sum();
            let resumes: u64 = tracks.iter().map(|t| t.upstream.retries()).sum();
            log_info(format!(
                "shared source closed: {bytes} bytes read upstream, {resumes} resumes"
            ));
        }
        if let Err(e) = inner.media.close().await {
            log_fine(format!("shared source close: {e}"));
        }
    }
}

/// The [`RelayMedia`] handed to a [`RelaySource`] for a [`SharedSource`]:
/// reads through the same buffers as the player's endpoint, as viewer
/// [`UPLOAD_VIEWER`]. Closing it leaves the shared source open.
#[derive(Clone)]
pub struct SharedUpload {
    inner: Arc<SharedInner>,
}

#[async_trait]
impl RelayMedia for SharedUpload {
    async fn open(&self) -> Result<Vec<RelayTrack>, RelayError> {
        open_source(&self.inner)
            .await
            .map_err(shared_error_into_relay)?;
        let upstream = self.inner.state.lock().upstream.clone();
        Ok(upstream
            .into_iter()
            .enumerate()
            .map(|(index, track)| {
                RelayTrack::new(
                    track.kind,
                    BufferBytes {
                        src: Arc::clone(&self.inner),
                        index,
                    },
                )
            })
            .collect())
    }

    async fn close(&self) -> Result<(), RelayError> {
        // The shared source owns the upstream.
        Ok(())
    }
}

/// A track read from the shared source's buffer (Dart `_BufferBytes`).
struct BufferBytes {
    src: Arc<SharedInner>,
    index: usize,
}

enum BufferReadState {
    Start {
        src: Arc<SharedInner>,
        index: usize,
        start: u64,
        end: u64,
    },
    Reading {
        read: RelayRead,
    },
    Done,
}

fn shared_error_into_relay(err: SharedSourceError) -> RelayError {
    Box::new(err)
}

/// `BufferBytes` errors keep [`RelayEnded`] as the stream error type (as
/// Dart's `_BufferBytes.read` throws `RelayEnded` itself), while other
/// readiness failures keep their message.
fn ready_error_into_relay(err: SharedSourceError) -> RelayError {
    if err.downcast_ref::<RelayEnded>().is_some() {
        Box::new(RelayEnded)
    } else {
        shared_error_into_relay(err)
    }
}

fn map_read_error(err: RelayReadError) -> RelayError {
    match err {
        RelayReadError::Ended(ended) => Box::new(ended),
        RelayReadError::Missing { offset } => Box::new(RelayReadError::Missing { offset }),
    }
}

#[async_trait]
impl RelayBytes for BufferBytes {
    async fn size(&self) -> Result<u64, RelayError> {
        if let Err(e) = wait_ready(self.src.as_ref()).await {
            return Err(ready_error_into_relay(e));
        }
        let st = self.src.state.lock();
        match st.tracks.get(self.index) {
            Some(track) => Ok(track.size),
            None => Err(Box::new(MessageError(format!(
                "shared source: track {} is not ready",
                self.index
            )))),
        }
    }

    fn read(&self, start: u64, end: u64) -> RelayByteStream {
        let initial = BufferReadState::Start {
            src: Arc::clone(&self.src),
            index: self.index,
            start,
            end,
        };
        let stream: RelayByteStream = stream::unfold(initial, |state| async move {
            let mut state = state;
            loop {
                match state {
                    BufferReadState::Start {
                        src,
                        index,
                        start,
                        end,
                    } => {
                        if let Err(e) = wait_ready(src.as_ref()).await {
                            let err = ready_error_into_relay(e);
                            return Some((Err(err), BufferReadState::Done));
                        }
                        if src.is_closed() {
                            let err: RelayError = Box::new(RelayEnded);
                            return Some((Err(err), BufferReadState::Done));
                        }
                        let read = {
                            let st = src.state.lock();
                            st.tracks
                                .get(index)
                                .map(|track| track.buffer.read(UPLOAD_VIEWER, start, end, None))
                        };
                        match read {
                            Some(read) => {
                                state = BufferReadState::Reading { read };
                                continue;
                            }
                            None => {
                                let err: RelayError = Box::new(MessageError(format!(
                                    "shared source: track {index} is not ready"
                                )));
                                return Some((Err(err), BufferReadState::Done));
                            }
                        }
                    }
                    BufferReadState::Reading { mut read } => match read.next().await {
                        Some(Ok(chunk)) => {
                            return Some((Ok(chunk), BufferReadState::Reading { read }));
                        }
                        Some(Err(e)) => {
                            return Some((Err(map_read_error(e)), BufferReadState::Done));
                        }
                        None => return None,
                    },
                    BufferReadState::Done => return None,
                }
            }
        })
        .boxed();
        stream
    }

    async fn close(&self) -> Result<(), RelayError> {
        Ok(())
    }
}

// ---------------------------------------------------------------- lifecycle

async fn open_source(inner: &Arc<SharedInner>) -> Result<(), SharedSourceError> {
    let mut slot = inner.opening.lock().await;
    if let Some(result) = slot.as_ref() {
        return result.clone();
    }
    let result = open_inner(inner).await;
    if let Err(e) = &result {
        inner.mark_ready_failed(e.clone());
    }
    *slot = Some(result.clone());
    result
}

async fn open_inner(inner: &Arc<SharedInner>) -> Result<(), SharedSourceError> {
    if inner.is_closed() {
        return Err(SharedSourceError::from(RelayEnded));
    }
    let upstream = inner.media.open().await?;
    if upstream.iter().any(|t| t.bytes.is_none()) {
        return Err(SharedSourceError::from(SharedSourceUnsupported::new(
            SEGMENTED_UNSUPPORTED,
        )));
    }
    let listener = TcpListener::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)).await?;
    let port = listener.local_addr()?.port();
    let mut st = inner.state.lock();
    if st.closed {
        drop(st);
        drop(listener);
        return Err(SharedSourceError::from(RelayEnded));
    }
    st.upstream = upstream;
    st.port = Some(port);
    let accept_inner = Arc::clone(inner);
    st.accept_task = Some(tokio::spawn(async move {
        accept_loop(accept_inner, listener).await;
    }));
    let sizes_inner = Arc::clone(inner);
    st.size_task = Some(tokio::spawn(async move {
        read_sizes(sizes_inner).await;
    }));
    drop(st);
    Ok(())
}

async fn wait_ready(inner: &SharedInner) -> Result<(), SharedSourceError> {
    let mut rx = inner.ready_tx.subscribe();
    loop {
        let state = (*rx.borrow()).clone();
        match state {
            ReadyState::Pending => {
                if rx.changed().await.is_err() {
                    return Err(SharedSourceError::from(RelayEnded));
                }
            }
            ReadyState::Ready => return Ok(()),
            ReadyState::Failed(e) => return Err(e),
        }
    }
}

async fn read_sizes(inner: Arc<SharedInner>) {
    let sw = Instant::now();
    if let Err(e) = read_sizes_inner(&inner, sw).await {
        inner.mark_ready_failed(e);
    }
}

async fn read_sizes_inner(inner: &Arc<SharedInner>, sw: Instant) -> Result<(), SharedSourceError> {
    let upstream = inner.state.lock().upstream.clone();
    let mut wrapped: Vec<Arc<ResumingBytes>> = Vec::with_capacity(upstream.len());
    for track in &upstream {
        let Some(bytes) = track.bytes.as_ref() else {
            return Err(SharedSourceError::from(SharedSourceUnsupported::new(
                SEGMENTED_UNSUPPORTED,
            )));
        };
        let mut resuming = ResumingBytes::from_arc(Arc::clone(bytes));
        if let Some(backoff) = &inner.backoff {
            resuming = resuming.with_backoff_arc(Arc::clone(backoff));
        }
        wrapped.push(Arc::new(resuming));
    }
    let size_futures = wrapped.iter().map(|w| {
        let w = Arc::clone(w);
        async move { w.size().await }
    });
    let results = join_all(size_futures).await;
    let mut sizes = Vec::with_capacity(results.len());
    for result in results {
        sizes.push(result?);
    }
    if inner.is_closed() {
        return Err(SharedSourceError::from(RelayEnded));
    }
    let budgets = relay_budgets_with(&sizes, inner.ahead, inner.back);
    let description = upstream
        .iter()
        .zip(sizes.iter())
        .map(|(track, size)| {
            format!(
                "{} {} bytes",
                if track.kind.is_empty() {
                    "file"
                } else {
                    track.kind.as_str()
                },
                size
            )
        })
        .collect::<Vec<_>>()
        .join(" + ");
    let next_id = Arc::new(AtomicU64::new(0));
    let mut tracks = Vec::with_capacity(upstream.len());
    for (i, track) in upstream.iter().enumerate() {
        let (ahead, back) = budgets[i];
        let counter = Arc::clone(&next_id);
        let buffer = RelayBuffer::with_options(RelayBufferOptions {
            ahead,
            back,
            wait_limit: inner.wait_limit,
            together: Some((PLAYER_VIEWER.to_string(), UPLOAD_VIEWER.to_string())),
            next_id: Some(Box::new(move || {
                counter.fetch_add(1, Ordering::Relaxed).wrapping_add(1)
            })),
            ..Default::default()
        });
        let kind = track.kind.clone();
        let bytes: Arc<dyn RelayBytes> = wrapped[i].clone();
        let relay_track = RelayTrack {
            kind: kind.clone(),
            bytes: Some(bytes),
            pieces: None,
        };
        let buffer_dyn: Arc<dyn TrackBuffer> = Arc::new(buffer.clone());
        let feed = Arc::new(LocalRelayFeed::new(relay_track, buffer_dyn));
        let feed_dyn: Arc<dyn RelayFeed> = feed.clone();
        buffer.attach(feed_dyn, sizes[i]);
        tracks.push(SharedTrack {
            kind,
            size: sizes[i],
            buffer,
            feed,
            upstream: Arc::clone(&wrapped[i]),
        });
    }
    let mut tracks = Some(tracks);
    let closed_before_commit = {
        let mut st = inner.state.lock();
        if st.closed {
            true
        } else {
            let port = st.port.unwrap_or(0);
            log_info(format!(
                "shared source: {description} in {} ms, the player on loopback port {port}",
                sw.elapsed().as_millis()
            ));
            st.tracks = tracks.take().expect("built tracks");
            inner.mark_ready_ok();
            false
        }
    };
    if closed_before_commit {
        if let Some(built) = tracks {
            // Dispose every buffer first: a close that aborts this task
            // cannot leave a filler task waiting on a live buffer.
            for track in &built {
                track.buffer.dispose();
            }
            for track in &built {
                track.feed.close().await;
            }
        }
        return Err(SharedSourceError::from(RelayEnded));
    }
    Ok(())
}

async fn accept_loop(inner: Arc<SharedInner>, listener: TcpListener) {
    loop {
        match listener.accept().await {
            Ok((stream, _peer)) => {
                let mut st = inner.state.lock();
                if st.closed {
                    drop(st);
                    drop(stream);
                    break;
                }
                let conn_inner = Arc::clone(&inner);
                let handle = tokio::spawn(async move {
                    serve_connection(conn_inner, stream).await;
                });
                st.conn_tasks.retain(|h| !h.is_finished());
                st.conn_tasks.push(handle);
            }
            Err(_) => {
                if inner.is_closed() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }
    }
}

// -------------------------------------------------------- loopback endpoint

fn generate_secret() -> String {
    let mut rng = rand::thread_rng();
    (0..16)
        .map(|_| {
            let nibble: u8 = rng.gen_range(0..16);
            char::from_digit(nibble as u32, 16).unwrap_or('0')
        })
        .collect()
}

fn player_urls(port: u16, secret: &str, tracks: usize) -> Vec<String> {
    (0..tracks)
        .map(|i| format!("http://127.0.0.1:{port}/{secret}/{i}"))
        .collect()
}

fn player_url_string(port: u16, secret: &str, tracks: usize) -> String {
    let urls = player_urls(port, secret, tracks);
    if urls.len() == 1 {
        urls.into_iter().next().unwrap_or_default()
    } else {
        mpv_edl(&urls)
    }
}

fn find_header_end(data: &[u8]) -> Option<usize> {
    if let Some(i) = data.windows(4).position(|w| w == &b"\r\n\r\n"[..]) {
        return Some(i);
    }
    data.windows(2).position(|w| w == &b"\n\n"[..])
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ParsedRequest {
    method: String,
    path: String,
    headers: Vec<(String, String)>,
}

impl ParsedRequest {
    fn header(&self, name: &str) -> Option<String> {
        self.headers
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.clone())
    }
}

fn path_from_target(target: &str) -> Option<String> {
    if target.starts_with("http://") || target.starts_with("https://") {
        return Url::parse(target).ok().map(|url| url.path().to_string());
    }
    let path = target.split('?').next().unwrap_or("");
    let path = path.split('#').next().unwrap_or("");
    Some(path.to_string())
}

fn parse_request_head(data: &[u8]) -> Option<ParsedRequest> {
    let end = find_header_end(data)?;
    let text = std::str::from_utf8(&data[..end]).ok()?;
    let mut lines = text
        .split('\n')
        .map(|line| line.strip_suffix('\r').unwrap_or(line));
    let request_line = lines.next()?;
    let mut parts = request_line.split_whitespace();
    let method = parts.next()?.to_string();
    let target = parts.next()?;
    let _version = parts.next()?;
    if parts.next().is_some() {
        return None;
    }
    let path = path_from_target(target)?;
    let mut headers = Vec::new();
    for line in lines {
        if line.is_empty() {
            continue;
        }
        let (name, value) = line.split_once(':')?;
        headers.push((name.trim().to_ascii_lowercase(), value.trim().to_string()));
    }
    Some(ParsedRequest {
        method,
        path,
        headers,
    })
}

fn decode_path_segment(segment: &str) -> Option<String> {
    percent_decode_str(segment)
        .decode_utf8()
        .ok()
        .map(|decoded| decoded.into_owned())
}

fn track_index_for_path(secret: &str, path: &str, tracks: usize) -> Option<usize> {
    let segments: Vec<String> = match path.strip_prefix('/') {
        Some(rest) => rest
            .split('/')
            .map(decode_path_segment)
            .collect::<Option<Vec<_>>>()?,
        None => path
            .split('/')
            .map(decode_path_segment)
            .collect::<Option<Vec<_>>>()?,
    };
    if segments.len() != 2 || segments[0].as_str() != secret {
        return None;
    }
    let index = segments[1].parse::<i64>().ok()?;
    if index < 0 {
        return None;
    }
    let index = usize::try_from(index).ok()?;
    if index < tracks { Some(index) } else { None }
}

enum PlayerAnswer {
    Range {
        status: u16,
        headers: IndexMap<String, String>,
        start: u64,
        end: u64,
        length: u64,
        has_body: bool,
    },
    Error {
        status: u16,
        headers: IndexMap<String, String>,
    },
}

fn resolve_player_range(range_header: Option<&str>, size: u64) -> PlayerAnswer {
    let size_i = i64::try_from(size).unwrap_or(i64::MAX);
    let res = resolve_media_request(range_header, size_i, "track", MediaGate::Ok);
    if res.status != 200 && res.status != 206 {
        return PlayerAnswer::Error {
            status: res.status,
            headers: res.headers,
        };
    }
    let start_i = res.start.max(0);
    let end_i = res.end.unwrap_or(size_i - 1);
    let length_i = res.content_length(size_i);
    let has_body = length_i > 0 && end_i >= start_i;
    let start = u64::try_from(start_i).unwrap_or(0);
    let end = if has_body {
        u64::try_from(end_i).unwrap_or(start)
    } else {
        start
    };
    let length = u64::try_from(length_i).unwrap_or(0);
    PlayerAnswer::Range {
        status: res.status,
        headers: res.headers,
        start,
        end,
        length,
        has_body,
    }
}

fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        206 => "Partial Content",
        400 => "Bad Request",
        404 => "Not Found",
        416 => "Range Not Satisfiable",
        502 => "Bad Gateway",
        _ => "Status",
    }
}

fn http_date_now() -> String {
    chrono::Utc::now()
        .format("%a, %d %b %Y %H:%M:%S GMT")
        .to_string()
}

/// The status line and headers `writeRelayRange` sends for a range answer.
fn range_head(status: u16, headers: &IndexMap<String, String>, length: u64, date: &str) -> String {
    let mut head = format!("HTTP/1.1 {status} {}\r\n", reason(status));
    head.push_str(&format!("date: {date}\r\n"));
    for (key, value) in headers {
        if key.eq_ignore_ascii_case("content-length") || key.eq_ignore_ascii_case("connection") {
            continue;
        }
        head.push_str(&format!("{key}: {value}\r\n"));
    }
    head.push_str(&format!(
        "content-length: {length}\r\nconnection: close\r\n\r\n"
    ));
    head
}

/// The status line and headers of a plain loopback answer (404/416/502).
fn plain_head(status: u16, headers: &IndexMap<String, String>, date: &str) -> String {
    let mut head = format!("HTTP/1.1 {status} {}\r\n", reason(status));
    head.push_str(&format!("date: {date}\r\n"));
    for (key, value) in headers {
        head.push_str(&format!("{key}: {value}\r\n"));
    }
    head.push_str("connection: close\r\ncontent-length: 0\r\n\r\n");
    head
}

async fn read_request(stream: &mut TcpStream) -> Option<ParsedRequest> {
    let mut data = Vec::with_capacity(1024);
    let mut buf = [0u8; 1024];
    loop {
        let n = match stream.read(&mut buf).await {
            Ok(0) | Err(_) => return None,
            Ok(n) => n,
        };
        data.extend_from_slice(&buf[..n]);
        if data.len() > MAX_REQUEST_HEAD {
            return None;
        }
        if find_header_end(&data).is_some() {
            return parse_request_head(&data);
        }
    }
}

async fn write_plain(stream: &mut TcpStream, status: u16, headers: &IndexMap<String, String>) {
    let head = plain_head(status, headers, &http_date_now());
    if stream.write_all(head.as_bytes()).await.is_ok() {
        let _ = stream.flush().await;
        let _ = stream.shutdown().await;
    }
}

enum ReadEvent {
    Closed,
    Data,
    TimedOut,
    Item(Option<Result<Bytes, RelayReadError>>),
}

enum FirstEvent {
    Closed,
    TimedOut,
    Item(Option<Result<Bytes, RelayReadError>>),
}

enum NextEvent {
    Closed,
    Item(Option<Result<Bytes, RelayReadError>>),
}

async fn first_body_event(
    body: &mut RelayRead,
    read_half: &mut OwnedReadHalf,
    deadline: tokio::time::Instant,
) -> FirstEvent {
    let mut buf = [0u8; 64];
    loop {
        let event = tokio::select! {
            biased;
            r = read_half.read(&mut buf) => match r {
                Ok(0) | Err(_) => ReadEvent::Closed,
                Ok(_) => ReadEvent::Data,
            },
            res = tokio::time::timeout_at(deadline, body.next()) => match res {
                Ok(item) => ReadEvent::Item(item),
                Err(_) => ReadEvent::TimedOut,
            },
        };
        match event {
            ReadEvent::Closed => return FirstEvent::Closed,
            ReadEvent::Data => continue,
            ReadEvent::TimedOut => return FirstEvent::TimedOut,
            ReadEvent::Item(item) => return FirstEvent::Item(item),
        }
    }
}

async fn next_body_event(body: &mut RelayRead, read_half: &mut OwnedReadHalf) -> NextEvent {
    let mut buf = [0u8; 64];
    loop {
        let event = tokio::select! {
            biased;
            r = read_half.read(&mut buf) => match r {
                Ok(0) | Err(_) => ReadEvent::Closed,
                Ok(_) => ReadEvent::Data,
            },
            next = body.next() => ReadEvent::Item(next),
        };
        match event {
            ReadEvent::Closed => return NextEvent::Closed,
            ReadEvent::Data => continue,
            ReadEvent::TimedOut => continue,
            ReadEvent::Item(item) => return NextEvent::Item(item),
        }
    }
}

async fn serve_connection(inner: Arc<SharedInner>, mut stream: TcpStream) {
    let empty: IndexMap<String, String> = IndexMap::new();
    let Some(req) = read_request(&mut stream).await else {
        write_plain(&mut stream, 400, &empty).await;
        return;
    };
    let track_count = inner.state.lock().upstream.len();
    let index = if req.method == "GET" || req.method == "HEAD" {
        track_index_for_path(&inner.secret, &req.path, track_count)
    } else {
        None
    };
    let Some(index) = index else {
        write_plain(&mut stream, 404, &empty).await;
        return;
    };
    let ready = tokio::time::timeout(inner.wait_limit, wait_ready(inner.as_ref())).await;
    if !matches!(ready, Ok(Ok(()))) {
        let status = if inner.is_closed() { 404 } else { 502 };
        write_plain(&mut stream, status, &empty).await;
        return;
    }
    if inner.is_closed() {
        write_plain(&mut stream, 404, &empty).await;
        return;
    }
    let track = {
        let st = inner.state.lock();
        st.tracks
            .get(index)
            .map(|track| (track.size, track.buffer.clone()))
    };
    let Some((size, buffer)) = track else {
        let status = if inner.is_closed() { 404 } else { 502 };
        write_plain(&mut stream, status, &empty).await;
        return;
    };
    let range_header = req.header("range");
    match resolve_player_range(range_header.as_deref(), size) {
        PlayerAnswer::Error { status, headers } => {
            write_plain(&mut stream, status, &headers).await;
        }
        PlayerAnswer::Range {
            status,
            headers,
            start,
            end,
            length,
            has_body,
        } => {
            let body = if req.method == "HEAD" || !has_body {
                None
            } else {
                Some(buffer.read(PLAYER_VIEWER, start, end, None))
            };
            serve_range_response(stream, index, status, &headers, length, body).await;
        }
    }
}

async fn serve_range_response(
    mut stream: TcpStream,
    track_index: usize,
    status: u16,
    headers: &IndexMap<String, String>,
    length: u64,
    body: Option<RelayRead>,
) {
    let head = range_head(status, headers, length, &http_date_now());
    let Some(mut body) = body else {
        if stream.write_all(head.as_bytes()).await.is_ok() {
            let _ = stream.flush().await;
            let _ = stream.shutdown().await;
        }
        return;
    };
    let (mut read_half, mut write_half) = stream.into_split();
    let header_wait = Duration::from_millis(RelayConstants::RELAY_HEADER_WAIT_MS);
    let deadline = tokio::time::Instant::now() + header_wait;
    let mut pending: Option<Option<Result<Bytes, RelayReadError>>> = None;
    let closed = match first_body_event(&mut body, &mut read_half, deadline).await {
        FirstEvent::Closed => true,
        FirstEvent::TimedOut => false,
        FirstEvent::Item(item) => {
            pending = Some(item);
            false
        }
    };
    let mut reset = false;
    if !closed
        && (write_half.write_all(head.as_bytes()).await.is_err()
            || write_half.flush().await.is_err())
    {
        reset = true;
    }
    if !closed && !reset {
        loop {
            let item = match pending.take() {
                Some(item) => item,
                None => match next_body_event(&mut body, &mut read_half).await {
                    NextEvent::Closed => break,
                    NextEvent::Item(item) => item,
                },
            };
            match item {
                Some(Ok(chunk)) => {
                    if write_half.write_all(&chunk).await.is_err()
                        || write_half.flush().await.is_err()
                    {
                        reset = true;
                        break;
                    }
                }
                Some(Err(e)) => {
                    let is_ended = matches!(&e, RelayReadError::Ended(_));
                    log_fine(format!(
                        "shared source: the player's read of track {track_index} broke: {e}"
                    ));
                    reset = !is_ended;
                    break;
                }
                None => break,
            }
        }
    }
    // The client's reader (a seek elsewhere, the player gone) ends the
    // buffer read before the socket closes.
    drop(body);
    // A relay ending closes the connection plainly; any other read failure
    // resets it (the player reconnects). std has no safe TCP RST; dropping
    // both halves closes the socket with the body truncated for a reset.
    if reset {
        drop(write_half);
        drop(read_half);
    } else {
        let _ = write_half.shutdown().await;
        drop(write_half);
        drop(read_half);
    }
}

// -------------------------------------------------------------------- tests

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;

    use starsync_core::relay::{RelayHttpException, UpstreamHttpException};

    fn url() -> Url {
        Url::parse("https://cdn.example/v.mp4").unwrap()
    }

    fn boxed<E: std::error::Error + Send + Sync + 'static>(err: E) -> RelayError {
        Box::new(err)
    }

    // ---- retry classification ----

    #[test]
    fn retry_classification_matches_dart() {
        assert!(retryable_upstream(&boxed(UpstreamHttpException::new(
            412,
            url()
        ))));
        assert!(retryable_upstream(&boxed(UpstreamHttpException::new(
            429,
            url()
        ))));
        assert!(retryable_upstream(&boxed(UpstreamHttpException::new(
            500,
            url()
        ))));
        assert!(retryable_upstream(&boxed(UpstreamHttpException::new(
            503,
            url()
        ))));
        assert!(!retryable_upstream(&boxed(UpstreamHttpException::new(
            403,
            url()
        ))));
        assert!(!retryable_upstream(&boxed(UpstreamHttpException::new(
            410,
            url()
        ))));
        assert!(!retryable_upstream(&boxed(UpstreamHttpException::new(
            404,
            url()
        ))));
        assert!(retryable_upstream(&boxed(RelayHttpException::new(
            "upstream ended early",
            url()
        ))));
        assert!(retryable_upstream(&boxed(io::Error::new(
            io::ErrorKind::ConnectionReset,
            "cut"
        ))));
        assert!(retryable_upstream(&boxed(io::Error::new(
            io::ErrorKind::TimedOut,
            "upstream sent nothing"
        ))));
        assert!(!retryable_upstream(&boxed(SharedSourceUnsupported::new(
            "final"
        ))));
    }

    #[test]
    fn default_backoff_doubles_to_eight_seconds_with_quarter_jitter() {
        for attempt in [0u32, 1, 2, 3, 4, 5, 100] {
            let base = (500u64 << attempt.min(4)).min(8000);
            let ms = default_backoff(attempt).as_millis() as u64;
            assert!(
                ms >= base && ms <= base + base / 4,
                "attempt {attempt}: {ms} ms not in {base}..={}",
                base + base / 4
            );
        }
    }

    // ---- URL / secret / path ----

    #[test]
    fn secret_is_sixteen_hex_digits() {
        let secret = generate_secret();
        assert_eq!(secret.len(), 16);
        assert!(secret.chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn player_urls_single_and_edl_match_dart() {
        let secret = "0123456789abcdef";
        let one = player_url_string(41234, secret, 1);
        assert_eq!(one, "http://127.0.0.1:41234/0123456789abcdef/0");
        let u0 = player_url_string(41234, secret, 1);
        let two = player_url_string(41234, secret, 2);
        let u1 = "http://127.0.0.1:41234/0123456789abcdef/1".to_string();
        assert_eq!(
            two,
            format!(
                "edl://!no_clip;%{}%{};!new_stream;!no_clip;%{}%{}",
                u0.len(),
                u0,
                u1.len(),
                u1
            )
        );
        assert!(two.contains("/0"));
        assert!(two.contains("/1"));
        assert_eq!(player_url_string(41234, secret, 0), "edl://");
    }

    #[test]
    fn track_path_needs_the_secret_and_an_in_range_track() {
        assert_eq!(track_index_for_path("secret", "/secret/0", 1), Some(0));
        assert_eq!(track_index_for_path("secret", "/secret/1", 2), Some(1));
        assert_eq!(track_index_for_path("nope", "/secret/0", 1), None);
        assert_eq!(track_index_for_path("secret", "/secret/1", 1), None);
        assert_eq!(track_index_for_path("secret", "/secret/-1", 1), None);
        assert_eq!(track_index_for_path("secret", "/secret/abc", 1), None);
        assert_eq!(track_index_for_path("secret", "/secret/0/", 1), None);
        assert_eq!(track_index_for_path("secret", "/secret", 1), None);
        // Dart's pathSegments decodes percent-encoding.
        assert_eq!(track_index_for_path("secret", "/sec%72et/0", 1), Some(0));
    }

    // ---- request parsing & range answers ----

    #[test]
    fn parses_request_line_headers_and_strips_query() {
        let raw = b"GET /secret/0?x=1 HTTP/1.1\r\nHost: 127.0.0.1\r\nRange: bytes=0-99\r\n\r\n";
        let req = parse_request_head(raw).expect("request");
        assert_eq!(req.method, "GET");
        assert_eq!(req.path, "/secret/0");
        assert_eq!(req.header("range").as_deref(), Some("bytes=0-99"));
        assert_eq!(req.header("missing"), None);

        let head = parse_request_head(b"HEAD /secret/0 HTTP/1.1\r\nrange: bytes=-50\r\n\r\n")
            .expect("head request");
        assert_eq!(head.method, "HEAD");
        assert_eq!(head.header("range").as_deref(), Some("bytes=-50"));

        assert!(parse_request_head(b"GET /secret/0 HTTP/1.1\r\n").is_none());
        assert!(parse_request_head(b"broken\r\n\r\n").is_none());

        let abs =
            parse_request_head(b"GET http://127.0.0.1:9/secret/0?y=2 HTTP/1.1\r\nHost: x\r\n\r\n")
                .expect("absolute-form");
        assert_eq!(abs.path, "/secret/0");
    }

    #[test]
    fn resolves_player_ranges_like_the_media_endpoint() {
        let answer = resolve_player_range(Some("bytes=1000-1999"), 3_145_851);
        match answer {
            PlayerAnswer::Range {
                status,
                headers,
                start,
                end,
                length,
                has_body,
            } => {
                assert_eq!(status, 206);
                assert_eq!(start, 1000);
                assert_eq!(end, 1999);
                assert_eq!(length, 1000);
                assert!(has_body);
                assert_eq!(
                    headers.get("accept-ranges").map(String::as_str),
                    Some("bytes")
                );
                assert_eq!(
                    headers.get("content-type").map(String::as_str),
                    Some("application/octet-stream")
                );
                assert_eq!(
                    headers.get("content-range").map(String::as_str),
                    Some("bytes 1000-1999/3145851")
                );
                assert_eq!(
                    headers.get("content-length").map(String::as_str),
                    Some("1000")
                );
            }
            PlayerAnswer::Error { status, .. } => panic!("unexpected {status}"),
        }
        match resolve_player_range(None, 3_145_851) {
            PlayerAnswer::Range {
                status,
                headers,
                start,
                end,
                length,
                has_body,
            } => {
                assert_eq!(status, 200);
                assert_eq!(
                    (start, end, length, has_body),
                    (0, 3_145_850, 3_145_851, true)
                );
                assert_eq!(
                    headers.get("content-length").map(String::as_str),
                    Some("3145851")
                );
            }
            PlayerAnswer::Error { status, .. } => panic!("unexpected {status}"),
        }
        match resolve_player_range(Some("bytes=-50"), 1000) {
            PlayerAnswer::Range {
                status,
                start,
                length,
                ..
            } => {
                assert_eq!((status, start, length), (206, 950, 50));
            }
            PlayerAnswer::Error { status, .. } => panic!("unexpected {status}"),
        }
        match resolve_player_range(Some("bytes=1000-"), 1000) {
            PlayerAnswer::Error { status, headers } => {
                assert_eq!(status, 416);
                assert_eq!(
                    headers.get("content-range").map(String::as_str),
                    Some("bytes */1000")
                );
            }
            PlayerAnswer::Range { status, .. } => panic!("unexpected {status}"),
        }
        match resolve_player_range(None, 0) {
            PlayerAnswer::Range {
                status,
                length,
                has_body,
                ..
            } => {
                assert_eq!(status, 200);
                assert_eq!(length, 0);
                assert!(!has_body);
            }
            PlayerAnswer::Error { status, .. } => panic!("unexpected {status}"),
        }
    }

    #[test]
    fn relay_range_head_matches_write_relay_range() {
        let date = "Mon, 01 Jan 2024 00:00:00 GMT";
        let headers = IndexMap::from([
            ("accept-ranges".to_string(), "bytes".to_string()),
            (
                "content-type".to_string(),
                "application/octet-stream".to_string(),
            ),
            ("content-range".to_string(), "bytes 0-99/1000".to_string()),
            ("content-length".to_string(), "100".to_string()),
        ]);
        assert_eq!(
            range_head(206, &headers, 100, date),
            "HTTP/1.1 206 Partial Content\r\n\
             date: Mon, 01 Jan 2024 00:00:00 GMT\r\n\
             accept-ranges: bytes\r\n\
             content-type: application/octet-stream\r\n\
             content-range: bytes 0-99/1000\r\n\
             content-length: 100\r\n\
             connection: close\r\n\r\n"
        );
        let empty: IndexMap<String, String> = IndexMap::new();
        assert_eq!(
            plain_head(416, &empty, date),
            "HTTP/1.1 416 Range Not Satisfiable\r\n\
             date: Mon, 01 Jan 2024 00:00:00 GMT\r\n\
             connection: close\r\n\
             content-length: 0\r\n\r\n"
        );
    }

    // ---- ResumingBytes accounting ----

    #[derive(Clone, Copy)]
    enum MockRead {
        Full,
        CutAfter(usize),
        Status(u16),
    }

    struct MockBytes {
        data: Bytes,
        url: Url,
        reads: Mutex<Vec<u64>>,
        read_script: Mutex<VecDeque<MockRead>>,
        size_script: Mutex<VecDeque<Result<u64, u16>>>,
    }

    impl MockBytes {
        fn new(data: Bytes) -> Arc<Self> {
            Arc::new(Self {
                data,
                url: url(),
                reads: Mutex::new(Vec::new()),
                read_script: Mutex::new(VecDeque::new()),
                size_script: Mutex::new(VecDeque::new()),
            })
        }
    }

    struct MockReadState {
        data: Bytes,
        url: Url,
        pos: u64,
        end: u64,
        read_start: u64,
        plan: MockRead,
        failed: bool,
    }

    #[async_trait]
    impl RelayBytes for MockBytes {
        async fn size(&self) -> Result<u64, RelayError> {
            match self.size_script.lock().pop_front() {
                Some(Ok(n)) => Ok(n),
                Some(Err(status)) => Err(Box::new(UpstreamHttpException::new(
                    status,
                    self.url.clone(),
                ))),
                None => Ok(self.data.len() as u64),
            }
        }

        fn read(&self, start: u64, end: u64) -> RelayByteStream {
            self.reads.lock().push(start);
            let plan = self
                .read_script
                .lock()
                .pop_front()
                .unwrap_or(MockRead::Full);
            let initial = MockReadState {
                data: self.data.clone(),
                url: self.url.clone(),
                pos: start,
                end,
                read_start: start,
                plan,
                failed: false,
            };
            let stream: RelayByteStream = stream::unfold(initial, |mut st| async move {
                if st.failed || st.pos > st.end {
                    return None;
                }
                let data_len = st.data.len() as u64;
                if st.pos >= data_len {
                    return None;
                }
                let eff_end = st.end.min(data_len - 1);
                if st.pos > eff_end {
                    return None;
                }
                match st.plan {
                    MockRead::Status(status) => {
                        st.failed = true;
                        let err: RelayError =
                            Box::new(UpstreamHttpException::new(status, st.url.clone()));
                        Some((Err(err), st))
                    }
                    MockRead::CutAfter(cut) => {
                        let limit = st.read_start.saturating_add(cut as u64);
                        if st.pos >= limit {
                            st.failed = true;
                            let err: RelayError = Box::new(io::Error::new(
                                io::ErrorKind::ConnectionReset,
                                "connection closed",
                            ));
                            return Some((Err(err), st));
                        }
                        let max_end = eff_end.min(limit - 1);
                        let n = ((max_end - st.pos + 1) as usize).min(64 * 1024);
                        let chunk = st.data.slice(st.pos as usize..st.pos as usize + n);
                        st.pos += n as u64;
                        Some((Ok(chunk), st))
                    }
                    MockRead::Full => {
                        let n = ((eff_end - st.pos + 1) as usize).min(64 * 1024);
                        let chunk = st.data.slice(st.pos as usize..st.pos as usize + n);
                        st.pos += n as u64;
                        Some((Ok(chunk), st))
                    }
                }
            })
            .boxed();
            stream
        }

        async fn close(&self) -> Result<(), RelayError> {
            Ok(())
        }
    }

    async fn collect(stream: &mut RelayByteStream) -> Result<Vec<u8>, RelayError> {
        let mut out = Vec::new();
        while let Some(item) = stream.next().await {
            out.extend_from_slice(&item?);
        }
        Ok(out)
    }

    #[tokio::test]
    async fn resuming_bytes_backs_off_and_stops_on_short_eof() {
        let mock = MockBytes::new(Bytes::from_static(b"abc"));
        let resuming = ResumingBytes::new(Arc::clone(&mock))
            .with_backoff(|_| Duration::from_millis(5))
            .with_give_up(Duration::from_millis(30));
        let mut stream = resuming.read(0, 4);
        assert_eq!(stream.next().await.unwrap().unwrap(), &b"abc"[..]);
        let err = stream.next().await.unwrap().unwrap_err();
        assert_eq!(err.downcast_ref::<io::Error>().unwrap().kind(), io::ErrorKind::UnexpectedEof);
        assert!(stream.next().await.is_none());
        assert_eq!(mock.reads.lock().as_slice(), &[0, 3]);
        assert_eq!(resuming.retries(), 1);
    }

    #[tokio::test]
    async fn resuming_bytes_goes_on_from_the_byte_it_reached() {
        let data = Bytes::from(
            (0..300_000u32)
                .map(|i| (i % 251) as u8)
                .collect::<Vec<u8>>(),
        );
        let mock = MockBytes::new(data.clone());
        {
            let mut script = mock.read_script.lock();
            script.push_back(MockRead::CutAfter(100_000));
            script.push_back(MockRead::CutAfter(30_000));
        }
        let resuming =
            ResumingBytes::new(Arc::clone(&mock)).with_backoff(|_| Duration::from_millis(1));
        let mut stream = resuming.read(0, data.len() as u64 - 1);
        let out = collect(&mut stream).await.expect("read");
        assert_eq!(out.as_slice(), &data[..]);
        assert_eq!(resuming.retries(), 2);
        assert_eq!(resuming.bytes_in(), data.len() as u64);
        assert_eq!(mock.reads.lock().as_slice(), &[0u64, 100_000, 130_000][..]);
    }

    #[tokio::test]
    async fn resuming_bytes_retries_412_and_429_and_5xx_but_403_is_final() {
        let data = Bytes::from_static(b"0123456789");
        let mock = MockBytes::new(data.clone());
        {
            let mut script = mock.read_script.lock();
            script.push_back(MockRead::Status(412));
            script.push_back(MockRead::Status(429));
            script.push_back(MockRead::Status(503));
        }
        let resuming =
            ResumingBytes::new(Arc::clone(&mock)).with_backoff(|_| Duration::from_millis(1));
        let mut stream = resuming.read(0, data.len() as u64 - 1);
        let out = collect(&mut stream).await.expect("read");
        assert_eq!(out.as_slice(), &data[..]);
        assert_eq!(resuming.retries(), 3);
        assert_eq!(mock.reads.lock().as_slice(), &[0u64, 0, 0, 0][..]);

        let mock = MockBytes::new(data);
        mock.read_script.lock().push_back(MockRead::Status(403));
        let resuming =
            ResumingBytes::new(Arc::clone(&mock)).with_backoff(|_| Duration::from_millis(1));
        let mut stream = resuming.read(0, 9);
        let err = stream
            .next()
            .await
            .expect("an error item")
            .expect_err("403 is final");
        assert_eq!(
            err.downcast_ref::<UpstreamHttpException>()
                .map(|e| e.status),
            Some(403)
        );
        assert_eq!(resuming.retries(), 0);
        assert!(stream.next().await.is_none());
        assert_eq!(mock.reads.lock().as_slice(), &[0u64][..]);
    }

    #[tokio::test]
    async fn resuming_bytes_size_retries_only_retryable_errors() {
        let data = Bytes::from(vec![0u8; 32]);
        let mock = MockBytes::new(data.clone());
        mock.size_script.lock().push_back(Err(412));
        let resuming =
            ResumingBytes::new(Arc::clone(&mock)).with_backoff(|_| Duration::from_millis(1));
        assert_eq!(resuming.size().await.expect("size"), 32);
        assert_eq!(resuming.retries(), 1);

        let mock = MockBytes::new(data);
        mock.size_script.lock().push_back(Err(403));
        let resuming = ResumingBytes::new(Arc::clone(&mock));
        let err = resuming.size().await.expect_err("403 is final");
        assert_eq!(
            err.downcast_ref::<UpstreamHttpException>()
                .map(|e| e.status),
            Some(403)
        );
        assert_eq!(resuming.retries(), 0);
    }

    #[tokio::test]
    async fn cancelling_while_waiting_to_resume_stops_at_once() {
        let mock = MockBytes::new(Bytes::from_static(b"abc"));
        mock.read_script.lock().push_back(MockRead::Status(503));
        let resuming =
            ResumingBytes::new(Arc::clone(&mock)).with_backoff(|_| Duration::from_secs(30));
        let sw = Instant::now();
        {
            let mut stream = resuming.read(0, 2);
            let timed = tokio::time::timeout(Duration::from_millis(50), stream.next()).await;
            assert!(timed.is_err(), "still backing off");
        }
        assert!(sw.elapsed() < Duration::from_secs(1));
        assert_eq!(mock.reads.lock().as_slice(), &[0u64][..]);
        assert_eq!(resuming.retries(), 1);
    }
}
