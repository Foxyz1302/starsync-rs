// Vendored from the MIT-licensed rustysync Starsync port (poland4000); see NOTICE.md.
// Upstream: crates/starsync-server/src/relay_buffer.rs
//! The server side of the relay: a media's byte stream buffered in memory
//! and served to any number of viewers.
//!
//! Port of `packages/server/lib/src/relay_buffer.dart`.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use bytes::{Bytes, BytesMut};
use futures_util::stream::{self, Stream, StreamExt};
use indexmap::IndexMap;
use parking_lot::Mutex;
use tokio::sync::{Notify, oneshot, watch};

use starsync_core::constants::RelayConstants;
use starsync_core::logging::{LogThrottle, create_logger};
use starsync_core::relay::RelayTrack;

use crate::relay_stats::FeedClock;

const SLICE: u64 = RelayConstants::RELAY_SLICE_BYTES as u64;

/// A viewer's read ended because its relay went (a swap, server stop):
/// not a failure, the response just ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RelayEnded;

impl fmt::Display for RelayEnded {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("relay ended")
    }
}

impl std::error::Error for RelayEnded {}

/// An error ending a [`RelayBuffer::read`] stream: the relay ended
/// ([`RelayEnded`]) or bytes did not arrive within the wait limit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RelayReadError {
    Ended(RelayEnded),
    Missing { offset: u64 },
}

impl RelayReadError {
    pub fn is_ended(&self) -> bool {
        matches!(self, RelayReadError::Ended(_))
    }
}

impl fmt::Display for RelayReadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RelayReadError::Ended(_) => f.write_str("relay ended"),
            RelayReadError::Missing { offset } => {
                write!(f, "relay: bytes at {offset} did not arrive")
            }
        }
    }
}

impl std::error::Error for RelayReadError {}

impl From<RelayEnded> for RelayReadError {
    fn from(ended: RelayEnded) -> Self {
        RelayReadError::Ended(ended)
    }
}

/// The wait before the next pull after `failures` failed ones in a row:
/// 250 ms doubling to [`RelayConstants::RELAY_RETRY_MAX_MS`] (a source whose
/// upstream keeps failing must not be asked again and again at once).
pub fn relay_retry_delay(failures: i64) -> Duration {
    if failures <= 0 {
        return Duration::ZERO;
    }
    let shift = (failures - 1).min(10) as u32;
    let ms = (250u64 << shift).min(RelayConstants::RELAY_RETRY_MAX_MS as u64);
    Duration::from_millis(ms)
}

/// What feeds a [`TrackBuffer`]: a member's relay channel, or the server
/// itself fetching a link ([`LocalRelayFeed`]).
pub trait RelayFeed: Send + Sync {
    /// Ask for bytes `start..=end`; they arrive via
    /// [`TrackBuffer::feed_bytes`] in order, then [`TrackBuffer::feed_end`].
    fn pull(&self, id: u64, start: u64, end: u64);

    /// Ask for piece `index` of a pieces track, whole (arrives like
    /// [`RelayFeed::pull`]).
    fn pull_piece(&self, id: u64, index: u64);

    fn cancel(&self, id: u64);

    /// Bytes of `id` reached the buffer (the remote feed acks them).
    fn arrived(&self, id: u64, n: u64) {
        let _ = (id, n);
    }
}

/// One track's buffer on the server: a byte stream ([`RelayBuffer`]) or
/// pieces (`PieceBuffer`).
#[async_trait]
pub trait TrackBuffer: Send + Sync {
    /// Budgets, set by the relay when a media's tracks share them.
    fn ahead(&self) -> u64;
    fn set_ahead(&self, ahead: u64);
    fn back(&self) -> u64;
    fn set_back(&self, back: u64);
    fn set_budgets(&self, ahead: u64, back: u64) {
        self.set_ahead(ahead);
        self.set_back(back);
    }
    fn live(&self) -> bool;
    fn cached_bytes(&self) -> u64;
    fn bytes_from_feed(&self) -> u64;
    fn bytes_to_viewers(&self) -> u64;
    fn add_bytes_to_viewers(&self, n: u64);
    /// Runs while this buffer has a pull in flight; the relay gives its
    /// tracks one, for the source's rate.
    fn clock(&self) -> FeedClock;
    fn set_clock(&self, clock: FeedClock);
    /// Waits for the feed's first connect, up to the wait limit.
    async fn ready(&self) -> bool;
    fn detach(&self, feed: Arc<dyn RelayFeed>);
    fn dispose(&self);
    fn feed_bytes(&self, id: u64, data: Bytes);
    fn feed_end(&self, id: u64);
    fn feed_fail(&self, id: u64, reason: &str);
}

/// A relay channel (`/r/.../source`) as a feed: `track` of the source's
/// media (`None`: a single file, the pull names no track).
pub struct ChannelRelayFeed {
    ack: Option<Arc<dyn Fn(u64, u64) + Send + Sync>>,
    send: Arc<dyn Fn(&str) + Send + Sync>,
    track: Option<usize>,
}

impl ChannelRelayFeed {
    pub fn new(send: impl Fn(&str) + Send + Sync + 'static, track: Option<usize>) -> Self {
        Self {
            send: Arc::new(send),
            ack: None,
            track,
        }
    }

    /// Defer formatting until the channel writer can combine ready credits.
    pub(crate) fn with_ack(mut self, ack: impl Fn(u64, u64) + Send + Sync + 'static) -> Self {
        self.ack = Some(Arc::new(ack));
        self
    }

    fn send_object(&self, object: serde_json::Map<String, serde_json::Value>) {
        let text = serde_json::Value::Object(object).to_string();
        (self.send)(&text);
    }
}

impl RelayFeed for ChannelRelayFeed {
    fn pull(&self, id: u64, start: u64, end: u64) {
        let mut m = serde_json::Map::new();
        m.insert("t".to_string(), serde_json::Value::from("pull"));
        m.insert("id".to_string(), serde_json::Value::from(id));
        if let Some(track) = self.track {
            m.insert("track".to_string(), serde_json::Value::from(track as u64));
        }
        m.insert("start".to_string(), serde_json::Value::from(start));
        m.insert("end".to_string(), serde_json::Value::from(end));
        self.send_object(m);
    }

    fn pull_piece(&self, id: u64, index: u64) {
        let mut m = serde_json::Map::new();
        m.insert("t".to_string(), serde_json::Value::from("pull"));
        m.insert("id".to_string(), serde_json::Value::from(id));
        if let Some(track) = self.track {
            m.insert("track".to_string(), serde_json::Value::from(track as u64));
        }
        m.insert("piece".to_string(), serde_json::Value::from(index));
        self.send_object(m);
    }

    fn cancel(&self, id: u64) {
        let mut m = serde_json::Map::new();
        m.insert("t".to_string(), serde_json::Value::from("cancel"));
        m.insert("id".to_string(), serde_json::Value::from(id));
        self.send_object(m);
    }

    fn arrived(&self, id: u64, n: u64) {
        if let Some(ack) = &self.ack {
            ack(id, n);
            return;
        }
        let mut m = serde_json::Map::new();
        m.insert("t".to_string(), serde_json::Value::from("ack"));
        m.insert("id".to_string(), serde_json::Value::from(id));
        m.insert("n".to_string(), serde_json::Value::from(n));
        self.send_object(m);
    }
}

/// Fetches `track` in this process (the "server fetches it" mode).
pub struct LocalRelayFeed {
    track: Arc<RelayTrack>,
    buffer: Arc<dyn TrackBuffer>,
    subs: Mutex<HashMap<u64, tokio::task::JoinHandle<()>>>,
}

impl LocalRelayFeed {
    pub fn new(track: impl Into<Arc<RelayTrack>>, buffer: Arc<dyn TrackBuffer>) -> Self {
        Self {
            track: track.into(),
            buffer,
            subs: Mutex::new(HashMap::new()),
        }
    }

    fn listen<S, D, E>(&self, id: u64, stream: S)
    where
        S: Stream<Item = Result<D, E>> + Send + 'static,
        D: Into<Bytes> + Send + 'static,
        E: fmt::Display + Send + 'static,
    {
        let buffer = self.buffer.clone();
        let handle = tokio::spawn(async move {
            let mut stream = Box::pin(stream);
            while let Some(item) = stream.next().await {
                match item {
                    Ok(chunk) => buffer.feed_bytes(id, chunk.into()),
                    Err(e) => {
                        buffer.feed_fail(id, &e.to_string());
                        return;
                    }
                }
            }
            buffer.feed_end(id);
        });
        let mut subs = self.subs.lock();
        subs.retain(|_, h| !h.is_finished());
        let old = subs.insert(id, handle);
        drop(subs);
        if let Some(old) = old {
            old.abort();
        }
    }

    /// A read cut off mid-request errors on cancel: moot.
    pub async fn close(&self) {
        let handles: Vec<_> = {
            let mut subs = self.subs.lock();
            subs.drain().map(|(_, h)| h).collect()
        };
        for handle in handles {
            handle.abort();
        }
        if let Some(bytes) = self.track.bytes.as_ref() {
            let _ = bytes.close().await;
        }
        if let Some(pieces) = self.track.pieces.as_ref() {
            let _ = pieces.close().await;
        }
    }
}

impl RelayFeed for LocalRelayFeed {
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

struct Viewer {
    name: String,
    pos: u64,
    open: u32,
    newest: u64,
    blocking: Option<(u64, u64)>,
    last_active: Instant,
}

impl Viewer {
    fn new(name: &str) -> Self {
        Self {
            name: name.to_string(),
            pos: 0,
            open: 0,
            newest: 0,
            blocking: None,
            last_active: Instant::now(),
        }
    }
}

struct Pull {
    id: u64,
    start: u64,
    end: u64,
    pos: u64,
    parts: Vec<Bytes>,
    filled: usize,
}

impl Pull {
    fn new(id: u64, start: u64, end: u64) -> Self {
        Self {
            id,
            start,
            end,
            pos: start,
            parts: Vec::new(),
            filled: 0,
        }
    }

    /// Bytes of the slice being filled from `from` (offset in the slice).
    fn part_from(&self, from: usize) -> Option<Bytes> {
        if from >= self.filled {
            return None;
        }
        if self.parts.len() == 1 {
            let p = &self.parts[0];
            return Some(if from == 0 {
                p.clone()
            } else {
                p.slice(from..)
            });
        }
        let mut out = BytesMut::with_capacity(self.filled - from);
        let mut at = 0usize;
        for p in &self.parts {
            let end = at + p.len();
            if end > from {
                let begin = if at >= from { 0 } else { from - at };
                out.extend_from_slice(&p[begin..]);
            }
            at = end;
        }
        Some(out.freeze())
    }

    fn take_slice(&mut self) -> Bytes {
        let out = if self.parts.len() == 1 {
            self.parts.pop().unwrap_or_else(Bytes::new)
        } else {
            let mut out = BytesMut::with_capacity(self.filled);
            for p in self.parts.drain(..) {
                out.extend_from_slice(&p);
            }
            out.freeze()
        };
        self.parts.clear();
        self.filled = 0;
        out
    }
}

struct State {
    ahead: u64,
    back: u64,
    pin: u64,
    new_id: Box<dyn Fn() -> u64 + Send + Sync>,
    together: Option<(String, String)>,
    feed: Option<Arc<dyn RelayFeed>>,
    size: u64,
    // Keep insertion age independent of the physical order after swap_remove.
    slices: IndexMap<u64, (u64, Bytes)>,
    slice_seq: u64,
    waiters: HashMap<u64, Vec<oneshot::Sender<()>>>,
    /// slice -> wait start
    blocked: IndexMap<u64, Instant>,
    /// The driving requests waiting on each blocked slice.
    blocked_by: HashMap<u64, HashSet<u64>>,
    viewers: HashMap<String, Viewer>,
    clock: FeedClock,
    pull_now: Option<Pull>,
    req_seq: u64,
    disposed: bool,
    failures: u32,
    retry_at: Option<Instant>,
    filler_running: bool,
    bytes_from_feed: u64,
    bytes_to_viewers: u64,
}

impl State {
    fn cache_slice(&mut self, index: u64, bytes: Bytes) {
        if let Some((_, current)) = self.slices.get_mut(&index) {
            *current = bytes;
        } else {
            self.slice_seq += 1;
            self.slices.insert(index, (self.slice_seq, bytes));
        }
    }
}

struct Inner {
    wait_limit: Duration,
    state: Mutex<State>,
    kick: Notify,
    moved_tx: watch::Sender<u64>,
    ready_tx: watch::Sender<bool>,
}

impl Inner {
    fn new(state: State, wait_limit: Duration) -> Self {
        let (moved_tx, _) = watch::channel(0u64);
        let (ready_tx, _) = watch::channel(false);
        Self {
            wait_limit,
            state: Mutex::new(state),
            kick: Notify::new(),
            moved_tx,
            ready_tx,
        }
    }

    fn wake_kick(&self) {
        self.kick.notify_one();
    }

    fn wake_held(&self) {
        if self.moved_tx.receiver_count() != 0 {
            self.moved_tx.send_modify(|v| *v = v.wrapping_add(1));
        }
    }
}

/// Options for [`RelayBuffer`], mirroring the Dart named parameters.
pub struct RelayBufferOptions {
    pub ahead: u64,
    pub back: u64,
    pub pin: u64,
    pub wait_limit: Duration,
    pub together: Option<(String, String)>,
    pub next_id: Option<Box<dyn Fn() -> u64 + Send + Sync>>,
}

impl Default for RelayBufferOptions {
    fn default() -> Self {
        Self {
            ahead: RelayConstants::RELAY_AHEAD_BYTES as u64,
            back: RelayConstants::RELAY_BACK_BYTES as u64,
            pin: RelayConstants::RELAY_PIN_BYTES as u64,
            wait_limit: Duration::from_secs(RelayConstants::RELAY_WAIT_SECS as u64),
            together: None,
            next_id: None,
        }
    }
}

fn default_next_id() -> Box<dyn Fn() -> u64 + Send + Sync> {
    let counter = Arc::new(AtomicU64::new(0));
    Box::new(move || counter.fetch_add(1, Ordering::Relaxed) + 1)
}

fn log_info(message: &str) {
    create_logger("relay").info(message);
}

fn log_warning(message: &str) {
    create_logger("relay").warning(message);
}

static PULL_FAIL_THROTTLE: OnceLock<Mutex<LogThrottle>> = OnceLock::new();

fn pull_fail_throttle() -> &'static Mutex<LogThrottle> {
    PULL_FAIL_THROTTLE.get_or_init(|| Mutex::new(LogThrottle::new(3, Duration::from_secs(30))))
}

/// The server side of the relay for one media: an in-memory buffer of
/// [`RelayConstants::RELAY_SLICE_BYTES`] slices filled from one
/// [`RelayFeed`] with one sequential pull at a time, served to any number
/// of viewers.
///
/// - Viewers only ever talk HTTP to the server; the feed never sees their
///   request pattern (mpv leaves superseded requests open but unread, and
///   jumps to the file's end for the index).
/// - Kept: the file's first and last [`pin`](Self::pin) bytes, plus `back`
///   behind the slowest and `ahead` past the furthest viewer. Evicted by
///   distance from the viewers, never LRU.
/// - Filled only while someone watches: a viewer blocked on a slice comes
///   first (oldest wait first); then read-ahead. A blocked viewer reads the
///   slice being filled as its bytes arrive, not once it is whole.
/// - Only a viewer's newest request moves its position or asks the feed
///   for anything; older ones still get bytes once they are buffered, and
///   stop holding the feed once superseded (a seek elsewhere).
/// - [`together`](Self::together): two viewers kept within `ahead` of each
///   other (see the field).
/// - Read-ahead never fetches a slice that would be the next one evicted.
///
/// Everything lives in memory: dropping the buffer is the cleanup.
#[derive(Clone)]
pub struct RelayBuffer {
    inner: Arc<Inner>,
}

impl Default for RelayBuffer {
    fn default() -> Self {
        Self::new()
    }
}

impl RelayBuffer {
    pub const SLICE: u64 = SLICE;

    pub fn new() -> Self {
        Self::with_options(RelayBufferOptions::default())
    }

    pub fn with_options(mut options: RelayBufferOptions) -> Self {
        let next_id = options.next_id.take().unwrap_or_else(default_next_id);
        let state = State {
            ahead: options.ahead,
            back: options.back,
            pin: options.pin,
            new_id: next_id,
            together: options.together,
            feed: None,
            size: 0,
            slices: IndexMap::new(),
            slice_seq: 0,
            waiters: HashMap::new(),
            blocked: IndexMap::new(),
            blocked_by: HashMap::new(),
            viewers: HashMap::new(),
            clock: FeedClock::new(),
            pull_now: None,
            req_seq: 0,
            disposed: false,
            failures: 0,
            retry_at: None,
            filler_running: false,
            bytes_from_feed: 0,
            bytes_to_viewers: 0,
        };
        Self {
            inner: Arc::new(Inner::new(state, options.wait_limit)),
        }
    }

    pub fn size(&self) -> u64 {
        self.inner.state.lock().size
    }

    pub fn pin(&self) -> u64 {
        self.inner.state.lock().pin
    }

    pub fn wait_limit(&self) -> Duration {
        self.inner.wait_limit
    }

    pub fn together(&self) -> Option<(String, String)> {
        self.inner.state.lock().together.clone()
    }

    pub fn live(&self) -> bool {
        let st = self.inner.state.lock();
        st.feed.is_some() && st.size > 0
    }

    pub fn cached_bytes(&self) -> u64 {
        let st = self.inner.state.lock();
        st.slices.values().map(|(_, s)| s.len() as u64).sum()
    }

    pub fn bytes_from_feed(&self) -> u64 {
        self.inner.state.lock().bytes_from_feed
    }

    pub fn bytes_to_viewers(&self) -> u64 {
        self.inner.state.lock().bytes_to_viewers
    }

    pub fn add_bytes_to_viewers(&self, n: u64) {
        let mut st = self.inner.state.lock();
        st.bytes_to_viewers = st.bytes_to_viewers.saturating_add(n);
    }

    pub fn ahead(&self) -> u64 {
        self.inner.state.lock().ahead
    }

    pub fn set_ahead(&self, ahead: u64) {
        self.inner.state.lock().ahead = ahead;
    }

    pub fn back(&self) -> u64 {
        self.inner.state.lock().back
    }

    pub fn set_back(&self, back: u64) {
        self.inner.state.lock().back = back;
    }

    pub fn set_budgets(&self, ahead: u64, back: u64) {
        let mut st = self.inner.state.lock();
        st.ahead = ahead;
        st.back = back;
    }

    pub fn clock(&self) -> FeedClock {
        self.inner.state.lock().clock.clone()
    }

    pub fn set_clock(&self, clock: FeedClock) {
        self.inner.state.lock().clock = clock;
    }

    /// Attaches a (re)connected feed for a file of `size` bytes. A different
    /// size means different content: the buffer starts over.
    pub fn attach(&self, feed: Arc<dyn RelayFeed>, size: u64) {
        let inner = &self.inner;
        let changed_from;
        let start_filler;
        {
            let mut st = inner.state.lock();
            if st.disposed {
                return;
            }
            changed_from = if st.size != 0 && st.size != size {
                let old = st.size;
                st.slices.clear();
                Some(old)
            } else {
                None
            };
            st.feed = Some(feed);
            st.size = size;
            inner.ready_tx.send_replace(true);
            if st.filler_running {
                inner.kick.notify_one();
                start_filler = false;
            } else {
                st.filler_running = true;
                start_filler = true;
            }
        }
        if let Some(old) = changed_from {
            log_info(&format!(
                "relay source changed size {old} -> {size}, dropping buffer"
            ));
        }
        if start_filler {
            match tokio::runtime::Handle::try_current() {
                Ok(handle) => {
                    handle.spawn(filler(inner.clone()));
                }
                Err(_) => {
                    // Metadata-only callers (sync tests, relay need): keep the
                    // feed attached; the next attach inside an async runtime
                    // starts the filler.
                    inner.state.lock().filler_running = false;
                }
            }
        }
    }

    /// The feed went away; buffered slices keep serving.
    pub fn detach(&self, feed: Arc<dyn RelayFeed>) {
        let mut st = self.inner.state.lock();
        let same = st
            .feed
            .as_ref()
            .is_some_and(|current| Arc::ptr_eq(current, &feed));
        if !same {
            return;
        }
        st.feed = None;
        set_pull(&mut st, None);
        drop(st);
        self.inner.wake_kick();
    }

    pub fn dispose(&self) {
        let inner = &self.inner;
        {
            let mut st = inner.state.lock();
            st.disposed = true;
            st.feed = None;
            set_pull(&mut st, None);
            st.slices.clear();
            let waiters = std::mem::take(&mut st.waiters);
            for (_, list) in waiters {
                for tx in list {
                    let _ = tx.send(());
                }
            }
            inner.ready_tx.send_replace(true);
            inner.wake_kick();
            inner.wake_held();
        }
    }

    pub fn feed_bytes(&self, id: u64, data: Bytes) {
        let inner = &self.inner;
        let arrived_feed: Option<Arc<dyn RelayFeed>>;
        let mut cancel: Option<(Arc<dyn RelayFeed>, u64)> = None;
        {
            let mut st = inner.state.lock();
            if st.disposed {
                return;
            }
            let mut pl = match st.pull_now.take() {
                Some(pl) if pl.id == id => pl,
                other => {
                    st.pull_now = other;
                    return;
                }
            };
            arrived_feed = st.feed.clone();
            st.bytes_from_feed = st.bytes_from_feed.saturating_add(data.len() as u64);
            let mut off = 0usize;
            let mut ended = false;
            while off < data.len() {
                let s = pl.pos / SLICE;
                let slice_end_excl = (s + 1).saturating_mul(SLICE).min(st.size);
                if pl.pos >= slice_end_excl {
                    // Past the end the feed claimed: protocol violation.
                    if pl.pos <= pl.end {
                        if let Some(feed) = st.feed.clone() {
                            cancel = Some((feed, pl.id));
                        }
                    }
                    st.clock.stop();
                    ended = true;
                    break;
                }
                let take = ((slice_end_excl - pl.pos) as usize).min(data.len() - off);
                if take == 0 {
                    if pl.pos <= pl.end {
                        if let Some(feed) = st.feed.clone() {
                            cancel = Some((feed, pl.id));
                        }
                    }
                    st.clock.stop();
                    ended = true;
                    break;
                }
                let chunk = data.slice(off..off + take);
                pl.parts.push(chunk);
                pl.filled += take;
                off += take;
                pl.pos += take as u64;
                let done = pl.pos == slice_end_excl;
                if done {
                    let whole = pl.take_slice();
                    st.cache_slice(s, whole);
                    // A whole slice came: the source works again.
                    st.failures = 0;
                    // A long pull stays within the budget as it goes.
                    evict(&mut st);
                }
                // Whole, or more of it: whoever waits on it reads on.
                if let Some(list) = st.waiters.remove(&s) {
                    for tx in list {
                        let _ = tx.send(());
                    }
                }
                if done && should_stop(&st, &pl, s) {
                    if pl.pos <= pl.end {
                        if let Some(feed) = st.feed.clone() {
                            cancel = Some((feed, pl.id));
                        }
                    }
                    st.clock.stop();
                    ended = true;
                    break;
                }
            }
            if !ended {
                // Put the still-running pull back; its clock was never stopped.
                st.pull_now = Some(pl);
            } else {
                inner.wake_kick();
            }
        }
        if let Some(feed) = arrived_feed {
            feed.arrived(id, data.len() as u64);
        }
        if let Some((feed, cancel_id)) = cancel {
            feed.cancel(cancel_id);
        }
    }

    pub fn feed_end(&self, id: u64) {
        let mut st = self.inner.state.lock();
        let matches = st.pull_now.as_ref().is_some_and(|pl| pl.id == id);
        if !matches {
            return;
        }
        set_pull(&mut st, None);
        st.failures = 0;
        drop(st);
        self.inner.wake_kick();
    }

    pub fn feed_fail(&self, id: u64, reason: &str) {
        let (failures, delay);
        {
            let mut st = self.inner.state.lock();
            let matches = st.pull_now.as_ref().is_some_and(|pl| pl.id == id);
            if !matches {
                return;
            }
            set_pull(&mut st, None);
            st.failures = st.failures.saturating_add(1);
            failures = st.failures;
            delay = relay_retry_delay(failures as i64);
            st.retry_at = Some(Instant::now() + delay);
        }
        let key = format!("{:p}", Arc::as_ptr(&self.inner));
        let pass = pull_fail_throttle().lock().allow(&key);
        if let Some(pass) = pass {
            let message = format!(
                "{pass}relay pull {id} failed ({failures} in a row, next in {} ms): {reason}",
                delay.as_millis()
            );
            log_warning(&message);
        }
        self.inner.wake_kick();
    }

    /// Waits for the size (the feed's first connect), up to `wait_limit`.
    pub async fn ready(&self) -> bool {
        if self.size() > 0 {
            return true;
        }
        let mut rx = self.inner.ready_tx.subscribe();
        let already = *rx.borrow();
        if !already {
            let wait_limit = self.inner.wait_limit;
            let _ = tokio::time::timeout(wait_limit, rx.changed()).await;
        }
        let st = self.inner.state.lock();
        st.size > 0 && !st.disposed
    }

    /// Streams `start..=end` to `viewer`. Dropping the stream (the viewer
    /// went away) ends it; a slice that never arrives ends it with an error
    /// after `wait_limit`; the buffer's [`dispose`](Self::dispose) with
    /// [`RelayEnded`].
    pub fn read(
        &self,
        viewer: &str,
        start: u64,
        end: u64,
        on_sent: Option<Box<dyn FnMut(u64) + Send>>,
    ) -> RelayRead {
        let state = ReadState {
            inner: self.inner.clone(),
            viewer: viewer.to_string(),
            start,
            end,
            off: start,
            req: 0,
            tail: false,
            started: false,
            done: false,
            on_sent,
            _guard: None,
        };
        let stream = stream::unfold(state, |mut st| async move {
            if st.done {
                return None;
            }
            if !st.started {
                let inner = st.inner.clone();
                let viewer = st.viewer.clone();
                let tail;
                let me;
                {
                    let mut state = inner.state.lock();
                    tail = (st.start as i128) >= (state.size as i128) - (state.pin as i128);
                    me = state.req_seq + 1;
                    state.req_seq = me;
                    let old_blocking = {
                        let v = state
                            .viewers
                            .entry(viewer.clone())
                            .or_insert_with(|| Viewer::new(&viewer));
                        if !tail {
                            // A seek: the request it supersedes stops holding
                            // the feed at once.
                            let was = v.blocking.take();
                            v.blocking = None;
                            v.newest = me;
                            v.pos = st.start;
                            was
                        } else {
                            None
                        }
                    };
                    if let Some((bs, breq)) = old_blocking {
                        if unblock(&mut state, bs, breq) {
                            inner.wake_kick();
                        }
                    }
                    if let Some(v) = state.viewers.get_mut(&viewer) {
                        v.open = v.open.saturating_add(1);
                        v.last_active = Instant::now();
                    }
                }
                inner.wake_kick();
                inner.wake_held();
                st.tail = tail;
                st.req = me;
                st.started = true;
                st._guard = Some(OpenGuard {
                    inner: inner.clone(),
                    viewer,
                });
            }
            loop {
                if st.off > st.end {
                    return None;
                }
                let chunk = match wait_bytes(&mut st).await {
                    Ok(chunk) if chunk.is_empty() => continue,
                    Ok(chunk) => chunk,
                    Err(error) => {
                        st.done = true;
                        return Some((Err(error), st));
                    }
                };
                let n = chunk.len();
                if let Some(cb) = st.on_sent.as_mut() {
                    cb(n as u64);
                }
                st.off += n as u64;
                st.inner.wake_kick();
                st.inner.wake_held();
                return Some((Ok(chunk), st));
            }
        });
        let stream: Pin<Box<dyn Stream<Item = Result<Bytes, RelayReadError>> + Send>> =
            Box::pin(stream);
        RelayRead { inner: stream }
    }
}

#[async_trait]
impl TrackBuffer for RelayBuffer {
    fn ahead(&self) -> u64 {
        RelayBuffer::ahead(self)
    }

    fn set_ahead(&self, ahead: u64) {
        RelayBuffer::set_ahead(self, ahead)
    }

    fn back(&self) -> u64 {
        RelayBuffer::back(self)
    }

    fn set_back(&self, back: u64) {
        RelayBuffer::set_back(self, back)
    }

    fn set_budgets(&self, ahead: u64, back: u64) {
        RelayBuffer::set_budgets(self, ahead, back)
    }

    fn live(&self) -> bool {
        RelayBuffer::live(self)
    }

    fn cached_bytes(&self) -> u64 {
        RelayBuffer::cached_bytes(self)
    }

    fn bytes_from_feed(&self) -> u64 {
        RelayBuffer::bytes_from_feed(self)
    }

    fn bytes_to_viewers(&self) -> u64 {
        RelayBuffer::bytes_to_viewers(self)
    }

    fn add_bytes_to_viewers(&self, n: u64) {
        RelayBuffer::add_bytes_to_viewers(self, n)
    }

    fn clock(&self) -> FeedClock {
        RelayBuffer::clock(self)
    }

    fn set_clock(&self, clock: FeedClock) {
        RelayBuffer::set_clock(self, clock)
    }

    async fn ready(&self) -> bool {
        RelayBuffer::ready(self).await
    }

    fn detach(&self, feed: Arc<dyn RelayFeed>) {
        RelayBuffer::detach(self, feed)
    }

    fn dispose(&self) {
        RelayBuffer::dispose(self)
    }

    fn feed_bytes(&self, id: u64, data: Bytes) {
        RelayBuffer::feed_bytes(self, id, data)
    }

    fn feed_end(&self, id: u64) {
        RelayBuffer::feed_end(self, id)
    }

    fn feed_fail(&self, id: u64, reason: &str) {
        RelayBuffer::feed_fail(self, id, reason)
    }
}

/// A viewer's read stream: chunks of bytes as they arrive.
pub struct RelayRead {
    inner: Pin<Box<dyn Stream<Item = Result<Bytes, RelayReadError>> + Send>>,
}

impl Stream for RelayRead {
    type Item = Result<Bytes, RelayReadError>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        this.inner.as_mut().poll_next(cx)
    }
}

struct OpenGuard {
    inner: Arc<Inner>,
    viewer: String,
}

impl Drop for OpenGuard {
    fn drop(&mut self) {
        {
            let mut st = self.inner.state.lock();
            if let Some(v) = st.viewers.get_mut(&self.viewer) {
                v.open = v.open.saturating_sub(1);
                v.last_active = Instant::now();
            }
        }
        self.inner.wake_held();
    }
}

struct BlockGuard {
    inner: Arc<Inner>,
    slice: u64,
    req: u64,
}

impl Drop for BlockGuard {
    fn drop(&mut self) {
        let mut st = self.inner.state.lock();
        if unblock(&mut st, self.slice, self.req) {
            self.inner.wake_kick();
        }
    }
}

struct ReadState {
    inner: Arc<Inner>,
    viewer: String,
    start: u64,
    end: u64,
    off: u64,
    req: u64,
    tail: bool,
    started: bool,
    done: bool,
    on_sent: Option<Box<dyn FnMut(u64) + Send>>,
    _guard: Option<OpenGuard>,
}

fn n_slices(size: u64) -> u64 {
    size.div_ceil(SLICE)
}

fn slice_end(size: u64, s: u64) -> u64 {
    s.saturating_add(1).saturating_mul(SLICE).min(size) - 1
}

fn set_pull(st: &mut State, pull: Option<Pull>) {
    if st.pull_now.is_some() != pull.is_some() {
        if pull.is_none() {
            st.clock.stop();
        } else {
            st.clock.start();
        }
    }
    st.pull_now = pull;
}

/// Ends the current pull. Returns the id to cancel on the feed when the
/// pull did not reach its end.
fn end_pull(st: &mut State) -> Option<u64> {
    let pull = st.pull_now.take()?;
    st.clock.stop();
    if pull.pos <= pull.end {
        Some(pull.id)
    } else {
        None
    }
}

fn pinned(st: &State, s: u64) -> bool {
    let off = s.saturating_mul(SLICE);
    off < st.pin || off.saturating_add(st.pin) >= st.size
}

fn held(st: &State, v: &Viewer) -> bool {
    let Some((a, b)) = &st.together else {
        return false;
    };
    let other_name = if v.name.as_str() == a.as_str() {
        Some(b.as_str())
    } else if v.name.as_str() == b.as_str() {
        Some(a.as_str())
    } else {
        None
    };
    let Some(other) = other_name.and_then(|name| st.viewers.get(name)) else {
        return false;
    };
    other.open > 0 && v.pos > other.pos.saturating_add(st.ahead)
}

fn held_name(st: &State, viewer: &str) -> bool {
    match st.viewers.get(viewer) {
        Some(v) => held(st, v),
        None => false,
    }
}

fn drives(st: &State, viewer: &str, req: u64, tail: bool) -> bool {
    if tail {
        return true;
    }
    match st.viewers.get(viewer) {
        Some(v) => v.newest == req,
        None => false,
    }
}

fn active_positions(st: &State) -> Vec<u64> {
    let now = Instant::now();
    st.viewers
        .values()
        .filter(|v| {
            (v.open > 0 || now.saturating_duration_since(v.last_active) < Duration::from_secs(60))
                && !held(st, v)
        })
        .map(|v| v.pos)
        .collect()
}

fn wanted(st: &State, s: u64) -> bool {
    if pinned(st, s) {
        return true;
    }
    let positions = active_positions(st);
    let Some(&min) = positions.iter().min() else {
        return false;
    };
    let max = positions.iter().max().copied().unwrap_or(min);
    let off = s as i128 * SLICE as i128;
    off >= min as i128 - st.back as i128 && off <= max as i128 + st.ahead as i128
}

/// How far slice `s` is from the viewers at `positions`; -1 pinned.
/// Behind a viewer costs more than ahead (it was already watched).
fn distance(st: &State, s: u64, positions: &[u64]) -> i128 {
    if pinned(st, s) {
        return -1;
    }
    let off = s as i128 * SLICE as i128;
    let mut d: i128 = 1 << 62;
    for &p in positions {
        let p = p as i128;
        let candidate = if off >= p { off - p } else { (p - off) * 4 };
        if candidate < d {
            d = candidate;
        }
    }
    d
}

fn has_waiter(st: &State, s: u64) -> bool {
    st.waiters
        .get(&s)
        .is_some_and(|list| list.iter().any(|tx| !tx.is_closed()))
}

fn evict(st: &mut State) {
    let limit = st
        .ahead
        .saturating_add(st.back)
        .saturating_add(st.pin.saturating_mul(2));
    let excess = (st.slices.len() as u64).saturating_sub(limit / SLICE) as usize;
    if excess == 0 {
        return;
    }
    let at = active_positions(st);
    // Stable farthest-first policy: older entries lose ties even after
    // swap-removal moved a younger slice into an earlier physical slot.
    let candidates = st.slices.iter().filter_map(|(&index, &(age, _))| {
        let d = distance(st, index, &at);
        (d >= 0 && !has_waiter(st, index)).then_some((d, std::cmp::Reverse(age), index))
    });
    if excess == 1 {
        // Normal steady state: a single new slice just crossed the limit.
        if let Some((_, _, index)) = candidates.max() {
            st.slices.swap_remove(&index);
        }
    } else {
        // A budget reduction can require multiple removals in one pass.
        let mut ranked: Vec<_> = candidates.collect();
        if ranked.len() > excess {
            ranked.select_nth_unstable_by(excess, |a, b| b.cmp(a));
        }
        for (_, _, index) in ranked.into_iter().take(excess) {
            st.slices.swap_remove(&index);
        }
    }
}

fn room_for(st: &State, s: u64) -> bool {
    let limit = st
        .ahead
        .saturating_add(st.back)
        .saturating_add(st.pin.saturating_mul(2));
    if (st.slices.len() as u64 + 1).saturating_mul(SLICE) <= limit {
        return true;
    }
    let at = active_positions(st);
    let d = distance(st, s, &at);
    if d < 0 {
        return true;
    }
    for &c in st.slices.keys() {
        if !has_waiter(st, c) && distance(st, c, &at) > d {
            return true;
        }
    }
    false
}

fn should_stop(st: &State, pl: &Pull, done: u64) -> bool {
    let next = done + 1;
    if next >= n_slices(st.size) || next.saturating_mul(SLICE) > pl.end {
        return false; // ends naturally
    }
    // Someone is blocked elsewhere: hand the feed over at this boundary.
    if st
        .blocked
        .keys()
        .any(|&w| w != next && w != next + 1 && !st.slices.contains_key(&w))
    {
        return true;
    }
    if st.slices.contains_key(&next) {
        return true;
    }
    if !wanted(st, next) {
        return true;
    }
    // Read-ahead nobody waits on stops where the next slice would be the
    // next one evicted (else a full buffer fetches and drops it in turn).
    let s = next - 1;
    !st.blocked.contains_key(&s) && !st.blocked.contains_key(&next) && !room_for(st, next)
}

fn next_missing(st: &State) -> Option<u64> {
    let mut best_blocked: Option<(u64, Instant)> = None;
    for (&s, &when) in st.blocked.iter() {
        if st.slices.contains_key(&s) {
            continue;
        }
        match best_blocked {
            Some((_, best_when)) if when >= best_when => {}
            _ => best_blocked = Some((s, when)),
        }
    }
    if let Some((s, _)) = best_blocked {
        return Some(s);
    }
    let active = active_positions(st);
    if active.is_empty() {
        return None; // nobody watches: fetch nothing
    }
    let n = n_slices(st.size);
    for s in 0..n {
        if s.saturating_mul(SLICE) >= st.pin {
            break;
        }
        if !st.slices.contains_key(&s) {
            return Some(s);
        }
    }
    let start = if st.size > st.pin {
        (st.size - st.pin) / SLICE
    } else {
        0
    };
    for s in start..n {
        if !st.slices.contains_key(&s) {
            return if room_for(st, s) { Some(s) } else { None };
        }
    }
    let mut starts = active;
    starts.sort_unstable();
    for p in starts {
        let mut s = p / SLICE;
        while s < n {
            let off = s.saturating_mul(SLICE);
            if off > p.saturating_add(st.ahead) {
                break;
            }
            if !st.slices.contains_key(&s) {
                return if room_for(st, s) { Some(s) } else { None };
            }
            s += 1;
        }
    }
    None
}

fn unblock(st: &mut State, s: u64, req: u64) -> bool {
    let empty = {
        let Some(by) = st.blocked_by.get_mut(&s) else {
            return false;
        };
        if !by.remove(&req) {
            return false;
        }
        by.is_empty()
    };
    if empty {
        st.blocked_by.remove(&s);
        st.blocked.shift_remove(&s);
        return true;
    }
    false
}

async fn wait_bytes(read: &mut ReadState) -> Result<Bytes, RelayReadError> {
    let inner = &read.inner;
    let viewer = read.viewer.as_str();
    let s = read.off / SLICE;
    let from = (read.off % SLICE) as usize;
    let req = read.req;
    let tail = read.tail;
    let wait_limit = inner.wait_limit;
    let mut deadline = Instant::now() + wait_limit;
    let mut guard = None;
    loop {
        enum Step {
            Waiter(oneshot::Receiver<()>),
            Held(watch::Receiver<u64>),
        }
        let (step, cancel) = {
            let mut st = inner.state.lock();
            if st.disposed {
                return Err(RelayReadError::Ended(RelayEnded));
            }
            let available = match st.slices.get(&s) {
                Some((_, whole)) => Some(whole.slice(from..)),
                None => match st.pull_now.as_ref() {
                    Some(pl) if pl.pos / SLICE == s && pl.start <= s * SLICE => pl.part_from(from),
                    _ => None,
                },
            };
            if let Some(mut data) = available {
                // Select, count and advance under one lock. The caller invokes
                // on_sent after this guard has been released.
                let n = (data.len() as u64).min(read.end - read.off + 1);
                data.truncate(n as usize);
                st.bytes_to_viewers = st.bytes_to_viewers.saturating_add(n);
                if let Some(v) = st.viewers.get_mut(viewer) {
                    v.last_active = Instant::now();
                    if !tail && v.newest == req {
                        v.pos = read.off + n;
                    }
                }
                return Ok(data);
            }
            if Instant::now() > deadline {
                return Err(RelayReadError::Missing { offset: read.off });
            } else if !pinned(&st, s)
                && drives(&st, viewer, req, tail)
                && held_name(&st, viewer)
            {
                // Too far past its partner: waits for it, asking nothing.
                if unblock(&mut st, s, req) {
                    inner.wake_kick();
                }
                let rx = inner.moved_tx.subscribe();
                (Step::Held(rx), None)
            } else {
                let is_driving = drives(&st, viewer, req, tail);
                let mut cancel = None;
                if is_driving {
                    guard.get_or_insert_with(|| BlockGuard {
                        inner: inner.clone(),
                        slice: s,
                        req,
                    });
                    st.blocked.entry(s).or_insert_with(Instant::now);
                    st.blocked_by.entry(s).or_default().insert(req);
                    if let Some(v) = st.viewers.get_mut(viewer) {
                        v.blocking = Some((s, req));
                    }
                    // A pull nobody waits on gives way at once; one serving
                    // another blocked viewer hands over at its next slice
                    // boundary.
                    let at = st.pull_now.as_ref().map(|pl| pl.pos / SLICE);
                    if let Some(at) = at {
                        if at != s && !st.blocked.contains_key(&at) {
                            if let Some(id) = end_pull(&mut st) {
                                if let Some(feed) = st.feed.clone() {
                                    cancel = Some((feed, id));
                                }
                            }
                            inner.wake_kick();
                        }
                    }
                    inner.wake_kick();
                } else if unblock(&mut st, s, req) {
                    inner.wake_kick();
                }
                let (tx, rx) = oneshot::channel();
                let list = st.waiters.entry(s).or_default();
                list.retain(|tx| !tx.is_closed());
                list.push(tx);
                (Step::Waiter(rx), cancel)
            }
        };
        if let Some((feed, id)) = cancel {
            feed.cancel(id);
        }
        match step {
            Step::Waiter(rx) => {
                let _ = tokio::time::timeout(Duration::from_secs(2), rx).await;
            }
            Step::Held(mut rx) => {
                deadline = Instant::now() + wait_limit;
                let _ = tokio::time::timeout(Duration::from_secs(2), rx.changed()).await;
            }
        }
    }
}

enum FillerAction {
    Exit,
    Sleep(Option<Duration>),
    Pull {
        feed: Arc<dyn RelayFeed>,
        id: u64,
        start: u64,
        end: u64,
    },
}

async fn filler(inner: Arc<Inner>) {
    loop {
        let action = {
            let mut st = inner.state.lock();
            (|| -> FillerAction {
                if st.disposed {
                    st.filler_running = false;
                    return FillerAction::Exit;
                }
                let Some(feed) = st.feed.clone() else {
                    return FillerAction::Sleep(None);
                };
                if st.pull_now.is_some() {
                    return FillerAction::Sleep(None);
                }
                if let Some(retry_at) = st.retry_at {
                    let now = Instant::now();
                    if now < retry_at {
                        return FillerAction::Sleep(Some(retry_at - now));
                    }
                    st.retry_at = None;
                }
                evict(&mut st);
                let Some(s) = next_missing(&st) else {
                    return FillerAction::Sleep(None);
                };
                let n = n_slices(st.size);
                let mut e = s;
                while e + 1 < n && !st.slices.contains_key(&(e + 1)) && wanted(&st, e + 1) {
                    e += 1;
                }
                let id = (st.new_id)();
                let start = s * SLICE;
                let end = slice_end(st.size, e);
                let pl = Pull::new(id, start, end);
                set_pull(&mut st, Some(pl));
                FillerAction::Pull {
                    feed,
                    id,
                    start,
                    end,
                }
            })()
        };
        match action {
            FillerAction::Exit => return,
            FillerAction::Sleep(limit) => {
                let limit = limit.unwrap_or_else(|| Duration::from_secs(5));
                let _ = tokio::time::timeout(limit, inner.kick.notified()).await;
            }
            FillerAction::Pull {
                feed,
                id,
                start,
                end,
            } => {
                feed.pull(id, start, end);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use futures_util::StreamExt;
    use tokio::time::{sleep, timeout};

    #[derive(Debug, Clone, PartialEq, Eq)]
    struct PullReq {
        id: u64,
        start: u64,
        end: u64,
    }

    struct TestFeed {
        pulls: Mutex<Vec<PullReq>>,
        cancels: Mutex<Vec<u64>>,
        acks: Mutex<Vec<(u64, u64)>>,
        buffer: Mutex<Option<RelayBuffer>>,
        data: Option<Bytes>,
    }

    impl TestFeed {
        fn manual() -> Arc<Self> {
            Arc::new(Self {
                pulls: Mutex::new(Vec::new()),
                cancels: Mutex::new(Vec::new()),
                acks: Mutex::new(Vec::new()),
                buffer: Mutex::new(None),
                data: None,
            })
        }

        fn auto(data: Bytes) -> Arc<Self> {
            Arc::new(Self {
                pulls: Mutex::new(Vec::new()),
                cancels: Mutex::new(Vec::new()),
                acks: Mutex::new(Vec::new()),
                buffer: Mutex::new(None),
                data: Some(data),
            })
        }

        fn bind(&self, buffer: &RelayBuffer) {
            *self.buffer.lock() = Some(buffer.clone());
        }

        fn pulls(&self) -> Vec<PullReq> {
            self.pulls.lock().clone()
        }

        fn cancel_ids(&self) -> Vec<u64> {
            self.cancels.lock().clone()
        }
    }

    impl RelayFeed for TestFeed {
        fn pull(&self, id: u64, start: u64, end: u64) {
            self.pulls.lock().push(PullReq { id, start, end });

            let Some(data) = self.data.as_ref() else {
                return;
            };
            let Some(buffer) = self.buffer.lock().clone() else {
                return;
            };
            let from = start as usize;
            let to_excl = (end as usize + 1).min(data.len());
            let mut pos = from;
            while pos < to_excl {
                let n = (to_excl - pos).min(64 * 1024);
                buffer.feed_bytes(id, data.slice(pos..pos + n));
                pos += n;
            }
            buffer.feed_end(id);
        }

        fn pull_piece(&self, id: u64, index: u64) {
            self.pulls.lock().push(PullReq {
                id,
                start: index,
                end: index,
            });
        }

        fn cancel(&self, id: u64) {
            self.cancels.lock().push(id);
        }

        fn arrived(&self, id: u64, n: u64) {
            self.acks.lock().push((id, n));
        }
    }

    async fn until<F: FnMut() -> bool>(mut cond: F, what: &str) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while !cond() {
            if tokio::time::Instant::now() > deadline {
                panic!("timed out waiting for {what}");
            }
            sleep(Duration::from_millis(5)).await;
        }
    }

    async fn read_all(mut read: RelayRead) -> Result<Vec<u8>, RelayReadError> {
        let mut out = Vec::new();
        while let Some(item) = read.next().await {
            out.extend_from_slice(&item?);
        }
        Ok(out)
    }

    async fn collect_read(read: RelayRead) -> Vec<u8> {
        read_all(read).await.expect("read failed")
    }

    fn bytes_of(len: usize) -> Bytes {
        Bytes::from(
            (0..len)
                .map(|i| ((i * 7 + (i >> 16)) % 251) as u8)
                .collect::<Vec<u8>>(),
        )
    }

    #[test]
    fn retry_delay_doubles_to_max_and_is_zero_without_failures() {
        assert_eq!(relay_retry_delay(0), Duration::ZERO);
        assert_eq!(relay_retry_delay(-1), Duration::ZERO);
        assert_eq!(relay_retry_delay(1), Duration::from_millis(250));
        assert_eq!(relay_retry_delay(2), Duration::from_millis(500));
        assert_eq!(relay_retry_delay(3), Duration::from_secs(1));
        assert_eq!(relay_retry_delay(4), Duration::from_secs(2));
        assert_eq!(relay_retry_delay(5), Duration::from_secs(4));
        assert_eq!(relay_retry_delay(6), Duration::from_secs(8));
        assert_eq!(
            relay_retry_delay(50),
            Duration::from_millis(RelayConstants::RELAY_RETRY_MAX_MS as u64)
        );
    }

    #[test]
    fn channel_feed_encodes_pull_piece_cancel_and_ack_frames() {
        let sent = Arc::new(Mutex::new(Vec::<String>::new()));
        let sink = sent.clone();
        let feed = ChannelRelayFeed::new(move |text| sink.lock().push(text.to_string()), Some(1));
        feed.pull(7, 0, 100);
        feed.pull_piece(8, 3);
        feed.cancel(9);
        feed.arrived(7, 42);

        let frames: Vec<serde_json::Value> = sent
            .lock()
            .iter()
            .map(|s| serde_json::from_str(s).expect("json"))
            .collect();
        assert_eq!(frames[0]["t"].as_str(), Some("pull"));
        assert_eq!(frames[0]["id"].as_u64(), Some(7));
        assert_eq!(frames[0]["track"].as_u64(), Some(1));
        assert_eq!(frames[0]["start"].as_u64(), Some(0));
        assert_eq!(frames[0]["end"].as_u64(), Some(100));
        assert_eq!(frames[1]["t"].as_str(), Some("pull"));
        assert_eq!(frames[1]["piece"].as_u64(), Some(3));
        assert_eq!(frames[2]["t"].as_str(), Some("cancel"));
        assert_eq!(frames[2]["id"].as_u64(), Some(9));
        assert_eq!(frames[3]["t"].as_str(), Some("ack"));
        assert_eq!(frames[3]["n"].as_u64(), Some(42));

        let single = Arc::new(Mutex::new(Vec::<String>::new()));
        let sink = single.clone();
        let feed = ChannelRelayFeed::new(move |text| sink.lock().push(text.to_string()), None);
        feed.pull(1, 2, 3);
        let text = single.lock()[0].clone();
        let frame: serde_json::Value = serde_json::from_str(&text).expect("json");
        assert!(frame.get("track").is_none());
    }

    #[tokio::test]
    async fn ready_waits_for_the_first_connect_up_to_the_wait_limit() {
        let buf = RelayBuffer::with_options(RelayBufferOptions {
            wait_limit: Duration::from_millis(30),
            ..Default::default()
        });
        assert!(!buf.ready().await);
        let feed = TestFeed::manual();
        buf.attach(feed, 4 * SLICE);
        assert!(buf.ready().await);
        buf.dispose();

        let disposed = RelayBuffer::with_options(RelayBufferOptions {
            wait_limit: Duration::from_millis(10),
            ..Default::default()
        });
        disposed.dispose();
        assert!(!disposed.ready().await);
    }

    #[tokio::test]
    async fn keeps_pinned_head_and_tail_plus_a_window_around_the_viewer() {
        let len = 5 * SLICE as usize + 500_000;
        let data = bytes_of(len);
        let buf = RelayBuffer::with_options(RelayBufferOptions {
            ahead: 2 * SLICE,
            back: SLICE,
            pin: SLICE,
            ..Default::default()
        });
        let feed = TestFeed::auto(data.clone());
        feed.bind(&buf);
        buf.attach(feed.clone(), len as u64);

        let got = collect_read(buf.read("a", 0, len as u64 - 1, None)).await;
        assert_eq!(got.as_slice(), &data[..]);
        sleep(Duration::from_millis(50)).await;
        assert!(
            buf.cached_bytes() <= 5 * SLICE,
            "cached {} bytes",
            buf.cached_bytes()
        );
        {
            let st = buf.inner.state.lock();
            let last = (len as u64 - 1) / SLICE;
            assert!(st.slices.contains_key(&0), "head pinned");
            assert!(st.slices.contains_key(&last), "tail pinned");
        }
        assert_eq!(buf.bytes_to_viewers(), len as u64);
        assert!(
            buf.bytes_from_feed() >= len as u64,
            "from feed {}",
            buf.bytes_from_feed()
        );
        assert!(!feed.pulls().is_empty());
        buf.dispose();
    }

    #[tokio::test]
    async fn cached_range_shares_storage_and_reports_after_unlock() {
        let buf = RelayBuffer::new();
        let data = bytes_of(128);
        {
            let mut st = buf.inner.state.lock();
            st.size = 128;
            st.cache_slice(0, data.clone());
        }
        let observed = buf.clone();
        let sent = Box::new(move |n| {
            let st = observed.inner.state.try_lock().expect("callback outside buffer lock");
            assert_eq!(n, 11);
            assert_eq!(st.bytes_to_viewers, 11);
            assert!(st.blocked.is_empty());
        });
        let mut stream = buf.read("a", 9, 19, Some(sent));
        let chunk = stream.next().await.unwrap().unwrap();
        assert_eq!(chunk.as_ref(), &data[9..20]);
        assert_eq!(chunk.as_ptr(), data[9..].as_ptr());
        assert!(stream.next().await.is_none());
        assert_eq!(buf.bytes_to_viewers(), 11);
    }

    #[test]
    fn equal_distance_eviction_keeps_age_order_after_swaps_and_replacement() {
        let buf = RelayBuffer::with_options(RelayBufferOptions {
            ahead: 2 * SLICE, back: 0, pin: 0, ..Default::default()
        });
        let mut st = buf.inner.state.lock();
        st.size = 12 * SLICE;
        // No viewers, so every unpinned entry has equal priority.
        for i in [6, 4, 7, 8] {
            st.cache_slice(i, Bytes::new());
            evict(&mut st);
        }
        assert!(st.slices.contains_key(&7) && st.slices.contains_key(&8));
        st.cache_slice(7, Bytes::from_static(b"replacement"));
        st.cache_slice(2, Bytes::new());
        st.cache_slice(1, Bytes::new());
        evict(&mut st);
        assert_eq!(st.slices.len(), 2);
        assert!(st.slices.contains_key(&2) && st.slices.contains_key(&1));
    }

    #[tokio::test]
    async fn eviction_keeps_pins_waited_slices_and_removes_the_farthest_first() {
        let buf = RelayBuffer::with_options(RelayBufferOptions {
            ahead: SLICE,
            back: SLICE,
            pin: SLICE,
            ..Default::default()
        });
        let feed = TestFeed::manual();
        buf.attach(feed, 20 * SLICE);
        {
            let mut st = buf.inner.state.lock();
            let mut v = Viewer::new("v");
            v.pos = 10 * SLICE;
            v.open = 1;
            v.last_active = Instant::now();
            st.viewers.insert("v".to_string(), v);
            for s in [0u64, 19, 11, 12, 3, 4, 2] {
                st.cache_slice(s, Bytes::from(vec![s as u8; 32]));
            }
            let (tx, rx) = oneshot::channel();
            st.waiters.insert(2, vec![tx]);
            evict(&mut st);
            // limit = ahead 1 + back 1 + 2 pinned slices = 4 slices.
            assert!(st.slices.contains_key(&0), "head pinned kept");
            assert!(st.slices.contains_key(&19), "tail pinned kept");
            assert!(st.slices.contains_key(&11), "nearest ahead kept");
            assert!(st.slices.contains_key(&2), "waited slice kept");
            assert!(!st.slices.contains_key(&3), "far behind removed");
            assert!(!st.slices.contains_key(&4), "behind removed next");
            assert!(!st.slices.contains_key(&12), "farther ahead removed");
            assert_eq!(st.slices.len(), 4);
            drop(rx);
        }
        buf.dispose();
    }

    #[tokio::test]
    async fn slowest_viewer_drives_read_ahead() {
        let buf = RelayBuffer::with_options(RelayBufferOptions {
            ahead: SLICE,
            back: 0,
            pin: 0,
            ..Default::default()
        });
        let feed = TestFeed::manual();
        buf.attach(feed, 12 * SLICE);
        {
            let mut st = buf.inner.state.lock();
            let mut fast = Viewer::new("fast");
            fast.pos = 8 * SLICE;
            fast.open = 1;
            st.viewers.insert("fast".to_string(), fast);
            let mut slow = Viewer::new("slow");
            slow.pos = 2 * SLICE;
            slow.open = 1;
            st.viewers.insert("slow".to_string(), slow);
            assert_eq!(next_missing(&st), Some(2), "the slowest viewer first");
        }
        buf.dispose();
    }

    #[tokio::test]
    async fn blocked_viewers_are_served_oldest_first_and_the_feed_hands_over_at_a_slice_boundary() {
        let size = 10 * SLICE;
        let buf = RelayBuffer::with_options(RelayBufferOptions {
            ahead: SLICE,
            back: 0,
            pin: 0,
            ..Default::default()
        });
        let feed = TestFeed::manual();
        buf.attach(feed.clone(), size);

        let buf_a = buf.clone();
        let a =
            tokio::spawn(
                async move { read_all(buf_a.read("a", 5 * SLICE, 5 * SLICE + 9, None)).await },
            );
        until(|| !feed.pulls().is_empty(), "a's pull").await;
        assert_eq!(feed.pulls()[0].start, 5 * SLICE);

        let buf_b = buf.clone();
        let b =
            tokio::spawn(
                async move { read_all(buf_b.read("b", 2 * SLICE, 2 * SLICE + 9, None)).await },
            );
        until(
            || buf.inner.state.lock().blocked.contains_key(&2),
            "b blocked on slice 2",
        )
        .await;
        sleep(Duration::from_millis(10)).await;

        let buf_c = buf.clone();
        let c =
            tokio::spawn(
                async move { read_all(buf_c.read("c", 8 * SLICE, 8 * SLICE + 9, None)).await },
            );
        until(
            || buf.inner.state.lock().blocked.contains_key(&8),
            "c blocked on slice 8",
        )
        .await;
        assert_eq!(
            feed.pulls().len(),
            1,
            "a's pull still serves a blocked viewer"
        );

        // Complete slice 5: the pull hands over to the oldest blocked slice.
        let first = feed.pulls()[0].clone();
        buf.feed_bytes(first.id, bytes_of(SLICE as usize));
        until(|| feed.pulls().len() >= 2, "hand-over pull").await;
        let second = feed.pulls()[1].clone();
        assert_eq!(second.start, 2 * SLICE, "b waited longest");
        assert!(
            feed.cancel_ids().contains(&first.id),
            "the old pull was cancelled: {:?}",
            feed.cancel_ids()
        );

        buf.dispose();
        let _ = timeout(Duration::from_secs(1), a).await;
        let _ = timeout(Duration::from_secs(1), b).await;
        let _ = timeout(Duration::from_secs(1), c).await;
    }

    #[tokio::test]
    async fn a_failing_source_backs_off_then_retries_at_once_after_bytes() {
        let size = 4 * SLICE;
        let buf = RelayBuffer::with_options(RelayBufferOptions {
            ahead: 2 * SLICE,
            back: 0,
            pin: 0,
            ..Default::default()
        });
        let feed = TestFeed::manual();
        buf.attach(feed.clone(), size);

        let buf_reader = buf.clone();
        let reader = tokio::spawn(async move { read_all(buf_reader.read("a", 0, 99, None)).await });
        until(|| !feed.pulls().is_empty(), "first pull").await;
        let first = feed.pulls()[0].clone();
        assert_eq!(first.start, 0);
        buf.feed_fail(first.id, "connection closed");
        {
            let st = buf.inner.state.lock();
            assert_eq!(st.failures, 1);
            assert!(st.pull_now.is_none());
            let retry = st.retry_at.expect("retry scheduled");
            assert!(retry > Instant::now() + Duration::from_millis(150));
        }
        sleep(Duration::from_millis(80)).await;
        assert_eq!(feed.pulls().len(), 1, "no pull before the backoff");
        until(|| feed.pulls().len() >= 2, "retry pull").await;
        let second = feed.pulls()[1].clone();
        assert_eq!(second.start, 0);

        buf.feed_bytes(second.id, Bytes::from(vec![7u8; SLICE as usize]));
        buf.feed_end(second.id);
        let got = timeout(Duration::from_secs(2), reader)
            .await
            .expect("reader")
            .expect("join")
            .expect("read");
        assert_eq!(got.len(), 100);
        assert_eq!(buf.inner.state.lock().failures, 0);

        // After the reset, the next failure waits 250 ms again.
        let buf_reader2 = buf.clone();
        let reader2 = tokio::spawn(async move {
            read_all(buf_reader2.read("b", 2 * SLICE, 2 * SLICE + 9, None)).await
        });
        until(
            || {
                let st = buf.inner.state.lock();
                st.failures == 0 && st.pull_now.is_some()
            },
            "pull after reset",
        )
        .await;
        let third_id = buf.inner.state.lock().pull_now.as_ref().expect("pull").id;
        buf.feed_fail(third_id, "again");
        {
            let st = buf.inner.state.lock();
            assert_eq!(st.failures, 1);
            let retry = st.retry_at.expect("retry scheduled");
            let now = Instant::now();
            assert!(retry > now + Duration::from_millis(150));
            assert!(retry <= now + Duration::from_millis(400));
        }
        buf.dispose();
        let _ = timeout(Duration::from_secs(1), reader2).await;
    }

    #[tokio::test]
    async fn together_holds_the_reader_far_ahead_and_always_serves_the_pinned_tail() {
        let size = 16 * SLICE;
        let data = Bytes::from(vec![9u8; size as usize]);
        let buf = RelayBuffer::with_options(RelayBufferOptions {
            ahead: 2 * SLICE,
            back: SLICE,
            pin: SLICE,
            together: Some(("player".to_string(), "upload".to_string())),
            ..Default::default()
        });
        let feed = TestFeed::auto(data.clone());
        feed.bind(&buf);
        buf.attach(feed.clone(), size);

        let mut player = buf.read("player", 0, size - 1, None);
        let first = timeout(Duration::from_secs(2), player.next())
            .await
            .expect("first chunk")
            .expect("item")
            .expect("bytes");
        assert!(!first.is_empty());

        let far = 10 * SLICE;
        let mut upload = buf.read("upload", far, far + SLICE - 1, None);
        assert!(
            timeout(Duration::from_millis(150), upload.next())
                .await
                .is_err(),
            "the upload is held while the player is open and further behind"
        );
        assert!(
            feed.pulls()
                .iter()
                .all(|p| p.end < far || p.start > far + SLICE - 1),
            "nothing asked upstream for the held reader: {:?}",
            feed.pulls()
        );

        // The pinned tail is never held.
        let tail_start = size - 1000;
        let mut tail_read = buf.read("upload", tail_start, size - 1, None);
        let tail = timeout(Duration::from_secs(2), tail_read.next())
            .await
            .expect("tail not held")
            .expect("item")
            .expect("bytes");
        assert_eq!(tail.as_ref(), &data[tail_start as usize..]);
        drop(tail_read);

        drop(player);
        let got = timeout(Duration::from_secs(2), upload.next())
            .await
            .expect("upload freed")
            .expect("item")
            .expect("bytes");
        assert!(!got.is_empty());
        assert!(got.iter().all(|&b| b == 9));

        drop(upload);
        buf.dispose();
    }

    #[tokio::test]
    async fn a_blocked_viewer_reads_the_slice_being_filled_as_bytes_arrive() {
        let size = 2 * SLICE;
        let data = bytes_of(size as usize);
        let buf = RelayBuffer::with_options(RelayBufferOptions {
            ahead: 2 * SLICE,
            back: 0,
            pin: 0,
            ..Default::default()
        });
        let feed = TestFeed::manual();
        buf.attach(feed.clone(), size);

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let buf_reader = buf.clone();
        let task = tokio::spawn(async move {
            let mut read = buf_reader.read("v", 0, size - 1, None);
            while let Some(item) = read.next().await {
                let chunk = item.expect("chunk");
                if tx.send(chunk).is_err() {
                    break;
                }
            }
        });
        until(|| !feed.pulls().is_empty(), "pull").await;
        let pull = feed.pulls()[0].clone();
        let first_n = 1000usize;
        buf.feed_bytes(pull.id, data.slice(0..first_n));
        let first = timeout(Duration::from_secs(1), rx.recv())
            .await
            .expect("partial chunk")
            .expect("channel");
        assert_eq!(first.as_ref(), &data[..first_n]);
        assert!(!buf.inner.state.lock().slices.contains_key(&0));

        buf.feed_bytes(pull.id, data.slice(first_n..size as usize));
        buf.feed_end(pull.id);
        let mut rest = Vec::new();
        while rest.len() < size as usize - first_n {
            let chunk = timeout(Duration::from_secs(1), rx.recv())
                .await
                .expect("more chunks")
                .expect("channel");
            rest.extend_from_slice(&chunk);
        }
        assert_eq!(&rest[..], &data[first_n..]);
        let _ = timeout(Duration::from_secs(1), task).await;

        assert_eq!(buf.bytes_from_feed(), size);
        assert_eq!(buf.bytes_to_viewers(), size);
        let acks = feed.acks.lock().clone();
        assert_eq!(acks.iter().map(|(_, n)| *n).sum::<u64>(), size);
        buf.dispose();
    }

    #[tokio::test]
    async fn concurrent_viewers_get_byte_exact_ranges() {
        let size = 5 * SLICE + 500_000;
        let data = bytes_of(size as usize);
        let buf = RelayBuffer::with_options(RelayBufferOptions {
            ahead: 2 * SLICE,
            back: SLICE,
            pin: SLICE,
            ..Default::default()
        });
        let feed = TestFeed::auto(data.clone());
        feed.bind(&buf);
        buf.attach(feed.clone(), size);

        let mut tasks = Vec::new();
        for (viewer, start, end) in [
            ("a", 0u64, size - 1),
            ("b", SLICE - 10, 3 * SLICE + 10),
            ("c", size - 777, size - 1),
            ("d", 2 * SLICE, 4 * SLICE + 100),
        ] {
            let b = buf.clone();
            tasks.push(tokio::spawn(async move {
                let got = collect_read(b.read(viewer, start, end, None)).await;
                (start, end, got)
            }));
        }
        let mut total = 0u64;
        for task in tasks {
            let (start, end, got) = task.await.expect("join");
            assert_eq!(
                got.as_slice(),
                &data[start as usize..=end as usize],
                "range {start}..{end}"
            );
            total += end - start + 1;
        }
        assert_eq!(buf.bytes_to_viewers(), total);
        assert!(
            buf.bytes_from_feed() >= size,
            "from feed {} for size {size}",
            buf.bytes_from_feed()
        );
        assert!(
            buf.bytes_from_feed() <= 2 * size,
            "from feed {} for size {size}",
            buf.bytes_from_feed()
        );
        assert!(
            buf.cached_bytes() <= 5 * SLICE,
            "cached {} bytes",
            buf.cached_bytes()
        );
        buf.dispose();
    }

    #[tokio::test]
    async fn cancel_and_dispose_end_reads_and_free_state() {
        let size = 4 * SLICE;
        let buf = RelayBuffer::with_options(RelayBufferOptions {
            ahead: SLICE,
            back: 0,
            pin: 0,
            ..Default::default()
        });
        let feed = TestFeed::manual();
        buf.attach(feed.clone(), size);

        let mut read = buf.read("v", 0, 9, None);
        assert!(
            timeout(Duration::from_millis(80), read.next())
                .await
                .is_err(),
            "no bytes yet"
        );
        {
            let st = buf.inner.state.lock();
            assert_eq!(st.viewers.get("v").map(|v| v.open), Some(1));
        }
        drop(read);
        {
            let st = buf.inner.state.lock();
            assert_eq!(st.viewers.get("v").map(|v| v.open), Some(0));
            assert!(st.blocked.is_empty(), "the dropped stream unblocked");
            assert!(st.blocked_by.is_empty());
        }

        let buf_reader = buf.clone();
        let task = tokio::spawn(async move {
            read_all(buf_reader.read("w", 2 * SLICE, 2 * SLICE + 9, None)).await
        });
        until(
            || feed.pulls().iter().any(|p| p.start == 2 * SLICE),
            "blocked viewer's pull",
        )
        .await;
        buf.dispose();
        assert_eq!(buf.cached_bytes(), 0);
        let result = timeout(Duration::from_secs(1), task)
            .await
            .expect("task")
            .expect("join");
        assert!(
            matches!(result, Err(RelayReadError::Ended(_))),
            "result: {result:?}"
        );
    }

    #[tokio::test]
    async fn a_buffer_runs_its_clock_while_a_pull_is_in_flight() {
        let clock = FeedClock::new();
        let buf = RelayBuffer::new();
        buf.set_clock(clock.clone());
        let feed = TestFeed::manual();
        buf.attach(feed.clone(), 3 * SLICE);

        let buf_reader = buf.clone();
        let reader = tokio::spawn(async move { read_all(buf_reader.read("v", 0, 9, None)).await });
        until(|| !feed.pulls().is_empty(), "pull").await;
        sleep(Duration::from_millis(30)).await;
        let busy = clock.busy();
        assert!(
            busy > Duration::ZERO,
            "clock runs while a pull is in flight"
        );

        let id = feed.pulls()[0].id;
        buf.feed_bytes(id, Bytes::from(vec![0u8; 3 * SLICE as usize]));
        buf.feed_end(id);
        let got = timeout(Duration::from_secs(1), reader)
            .await
            .expect("reader")
            .expect("join")
            .expect("read");
        assert_eq!(got.len(), 10);
        let after = clock.busy();
        sleep(Duration::from_millis(30)).await;
        assert_eq!(clock.busy(), after, "idle: the clock stopped");
        buf.dispose();
    }
}
