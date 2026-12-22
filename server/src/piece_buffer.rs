// Vendored from the MIT-licensed rustysync Starsync port (poland4000); see NOTICE.md.
// Upstream: crates/starsync-server/src/piece_buffer.rs
//! Port of `packages/server/lib/src/piece_buffer.dart` (SRV-13): the server
//! side of a pieces track (see `relay_pieces.dart` in core and
//! ARCHITECTURE.md "Relay"): pieces by index in memory, each filled by one
//! whole pull, served whole (a Range inside a piece is the route's job).
//!
//! - Fill order: a viewer blocked on a piece (oldest wait first), the init
//!   and key pieces the viewers' segments use, then segments ahead of each
//!   viewer, slowest first, up to the `ahead` budget.
//! - A viewer's position is its newest requested segment; a superseded
//!   request still gets its piece but no longer drives the feed, and a pull
//!   nobody waits on gives way to a blocked viewer at once.
//! - Kept: every init and key piece, plus segments by distance from the
//!   viewers (`ahead` + `back` bytes; behind a viewer costs 4x), never LRU.
//!   Sizes before a piece arrives are estimated from the bytes per second
//!   of the ones that did, else [`rate`](PieceBuffer::rate).
//! - A failed pull is retried with backoff ([`relay_retry_delay`]),
//!   reset to none once a piece arrives.
//!
//! # Concurrency model (Dart single isolate -> tokio)
//!
//! A [`PieceBuffer`] is a cheap clone handle over shared state
//! (`parking_lot::Mutex`, never held across `.await`). One filler task (the
//! Dart `_filler` loop) is spawned on the first [`attach`](PieceBuffer::attach)
//! and exits on [`dispose`](PieceBuffer::dispose); a `Notify` takes the place
//! of the Dart `_kick` completer and a `watch` channel the `_ready` one.
//! Viewers waiting on a piece park on per-piece `oneshot` waiters with a 2 s
//! poll against their `waitLimit` deadline, like the Dart completer loop.
//!
//! # Interface assumptions (integration seams)
//!
//! This module is written against the canonical module layout of the port;
//! the following APIs are assumed and must be reconciled by the integration
//! pass if the parallel ports named them differently (all are stubs today):
//!
//! - `starsync_core::relay_pieces` (CORE-16): `RelayPieceList` with a public
//!   `pieces: Vec<RelayPiece>`, `same_shape(&self, &RelayPieceList) -> bool`
//!   and `playlist(&self) -> String`; `RelayPiece` with `is_segment(&self)`,
//!   and public `d: f64`, `map: Option<usize>`, `key: Option<usize>` fields.
//! - `crate::relay_buffer` (SRV-13, parallel port): the `RelayFeed` trait
//!   (`pull`, `pull_piece(id, index)`, `cancel(id)`, `arrived(id, n)`), the
//!   `TrackBuffer` trait shaped like the Dart interface (see the
//!   [`TrackBuffer`] impl below) and `relay_retry_delay(failures: u32)`.
//! - `crate::relay_stats` (SRV-19): `FeedClock` with `Default`, `start()`,
//!   `stop()`, shared as `Arc<Mutex<FeedClock>>` so a media's tracks share
//!   one clock.
//! - Budget/wait defaults mirror `RelayConstants` (constants.dart, CORE-1):
//!   switch the consts below to `starsync_core::constants` when it lands.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use bytes::{Bytes, BytesMut};
use parking_lot::Mutex;
use tokio::sync::{Notify, oneshot, watch};

use starsync_core::relay_pieces::RelayPieceList;

use crate::relay_buffer::{RelayFeed, TrackBuffer, relay_retry_delay};
use crate::relay_stats::FeedClock;

/// Defaults mirror `RelayConstants` in `packages/core/lib/src/constants.dart`.
const RELAY_AHEAD_BYTES: u64 = 256 << 20;
/// Defaults mirror `RelayConstants` in `packages/core/lib/src/constants.dart`.
const RELAY_BACK_BYTES: u64 = 64 << 20;
/// Defaults mirror `RelayConstants` in `packages/core/lib/src/constants.dart`.
const RELAY_WAIT_SECS: u64 = 60;
/// The filler's idle wait (the Dart `_sleep` default).
const FILLER_IDLE: Duration = Duration::from_secs(5);
/// How long a viewer's waiter parks before it re-checks (Dart: 2 s completer timeout).
const WAIT_POLL: Duration = Duration::from_secs(2);
/// A viewer stays active this long after its last request (Dart `_active`).
const VIEWER_ACTIVE_WINDOW: Duration = Duration::from_secs(60);

/// Pull-id generator; the tracks of one media share one sequence (one
/// channel), handed to every buffer by the relay (Dart `nextId`).
pub type NextId = Arc<dyn Fn() -> u64 + Send + Sync>;

fn counter() -> NextId {
    let n = AtomicU64::new(0);
    Arc::new(move || n.fetch_add(1, Ordering::Relaxed) + 1)
}

/// One pull being filled (Dart `_PiecePull`): its id, the piece, the chunks
/// so far.
struct PiecePull {
    id: u64,
    piece: usize,
    buf: BytesMut,
}

/// A viewer (Dart `_Viewer`).
#[derive(Debug)]
struct Viewer {
    /// Its newest requested segment; `None` until the first one.
    pos: Option<usize>,
    /// That segment, while it is missing.
    waiting: Option<usize>,
    waiting_count: usize,
    wait_epoch: u64,
    wait_since: Instant,
    /// Requests in flight.
    open: u32,
    last_active: Instant,
}

impl Viewer {
    fn new() -> Self {
        Viewer {
            pos: None,
            waiting: None,
            waiting_count: 0,
            wait_epoch: 0,
            wait_since: Instant::now(),
            open: 0,
            last_active: Instant::now(),
        }
    }
}

/// All mutable state of one [`PieceBuffer`] (the Dart fields).
struct Inner {
    ahead: u64,
    back: u64,
    /// Bytes per second assumed before any segment has arrived.
    rate: f64,
    feed: Option<Arc<dyn RelayFeed>>,
    /// The track's shape, once the feed has connected.
    list: Option<Arc<RelayPieceList>>,
    /// The media playlist viewers open, cached (`_playlist`).
    playlist: Option<String>,
    /// Cached pieces by index.
    pieces: HashMap<usize, Bytes>,
    /// Known sizes, kept after eviction.
    sizes: HashMap<usize, u64>,
    /// Media seconds and bytes of the segments that arrived, for estimates.
    known_secs: f64,
    known_bytes: u64,
    /// Bytes of cached segments, as of the last eviction pass.
    cached_seg_bytes: u64,
    shape: u64,
    /// Per-piece waiters, completed by `feed_end` and `dispose`.
    waiters: HashMap<usize, Vec<oneshot::Sender<()>>>,
    /// Init/key piece a request waits on -> (since, count) (Dart `_aux`).
    aux: HashMap<usize, (Instant, usize)>,
    viewers: HashMap<String, Viewer>,
    clock: FeedClock,
    pull: Option<PiecePull>,
    bytes_from_feed: u64,
    bytes_to_viewers: u64,
    /// When the next pull may start (backoff).
    retry_at: Option<Instant>,
    /// Failed pulls in a row (backoff).
    failures: u32,
    disposed: bool,
    throttle: LogThrottle,
}

impl Inner {
    /// The track's average bytes per second from the segments in so far;
    /// `None` before a minute of it has arrived.
    fn bytes_per_sec(&self) -> Option<f64> {
        if self.known_secs >= 60.0 {
            Some(self.known_bytes as f64 / self.known_secs)
        } else {
            None
        }
    }

    /// Size estimate of piece `i` (Dart `_est`): the known size, else from
    /// the bytes per second so far (or [`Inner::rate`]); init/key pieces 0
    /// before they arrive.
    fn est(&self, i: usize) -> f64 {
        if let Some(&known) = self.sizes.get(&i) {
            return known as f64;
        }
        let Some(list) = &self.list else { return 0.0 };
        let Some(p) = list.pieces.get(i) else {
            return 0.0;
        };
        if !p.is_segment() {
            return 0.0;
        }
        let bps = if self.known_secs > 0.0 {
            self.known_bytes as f64 / self.known_secs
        } else {
            self.rate
        };
        bps * p.d()
    }

    /// Only differences matter. Start at the earliest cached segment or
    /// viewer and stop at the next segment beyond the latest of those.
    /// The fill loop stops at its first missing segment, so it can never
    /// query a distance beyond this window, even after eviction.
    fn offsets(&self, list: &RelayPieceList, positions: &[usize]) -> Offsets {
        let mut first = list.pieces.len();
        let mut last = 0;
        for &i in positions.iter().chain(self.pieces.keys()) {
            if list.pieces[i].is_segment() {
                first = first.min(i);
                last = last.max(i);
            }
        }
        if first > last {
            return Offsets { first, bytes: Vec::new() };
        }
        let mut bytes = Vec::with_capacity(last - first + 2);
        let mut offset = 0.0;
        for i in first..list.pieces.len() {
            bytes.push(offset);
            if i > last && list.pieces[i].is_segment() {
                break;
            }
            offset += self.est(i);
        }
        Offsets { first, bytes }
    }

    /// Whether a viewer still waits on piece `i` for its fill decisions
    /// (Dart `_waited`): an init/key request (`_aux`) or a viewer's newest
    /// request. Superseded requests do not count.
    fn waited(&self, i: usize) -> bool {
        self.aux.contains_key(&i) || self.viewers.values().any(|v| v.waiting == Some(i))
    }

    /// Cached segments past the budget, farthest first (Dart `_evict`);
    /// returns the distance of the farthest segment kept (a fill farther
    /// than it would only be evicted again).
    fn evict(&mut self, off: &Offsets, positions: &[usize]) -> f64 {
        let Some(list) = self.list.clone() else {
            return f64::INFINITY;
        };
        let segments = self.pieces.iter().filter(|&(&i, _)| list.pieces[i].is_segment());
        let mut total: u64 = segments.clone().map(|(_, bytes)| bytes.len() as u64).sum();
        let limit = self.ahead.saturating_add(self.back);
        if total <= limit {
            self.cached_seg_bytes = total;
            // Read-ahead only needs the maximum distance, not the full order.
            return segments.map(|(&i, _)| distance(i, off, positions))
                .reduce(f64::max).unwrap_or(f64::INFINITY);
        }

        // Evaluate viewer distances once per segment even under pressure.
        let mut cached: Vec<_> = segments.map(|(&i, _)| (i, distance(i, off, positions))).collect();
        cached.sort_by(|a, b| b.1.total_cmp(&a.1));
        let mut keep = f64::INFINITY;
        for (i, d) in cached {
            if total <= limit {
                keep = d;
                break;
            }
            if !self.waited(i) {
                if let Some(p) = self.pieces.remove(&i) {
                    total -= p.len() as u64;
                }
            }
        }
        self.cached_seg_bytes = total;
        keep
    }

    /// The active viewers' positions, slowest first (Dart `_active` +
    /// the sort in `_nextMissing`): positioned, and a request in flight or
    /// seen within the last minute.
    fn active_positions(&self) -> Vec<usize> {
        let now = Instant::now();
        let mut positions: Vec<usize> = self
            .viewers
            .values()
            .filter(|v| {
                v.pos.is_some()
                    && (v.open > 0 || now.duration_since(v.last_active) < VIEWER_ACTIVE_WINDOW)
            })
            .filter_map(|v| v.pos)
            .collect();
        positions.sort_unstable();
        positions
    }

    /// The next piece to pull (Dart `_nextMissing`): a blocked viewer's
    /// piece (oldest wait first), the init/key pieces the viewers' segments
    /// use, then segments ahead of each viewer, slowest first, up to the
    /// ahead budget. `None` when nothing is wanted.
    fn next_missing(&mut self) -> Option<usize> {
        let list = self.list.clone()?;
        let positions = self.active_positions();
        let off = self.offsets(&list, &positions);
        let keep = self.evict(&off, &positions);

        // Blocked pieces: a viewer's missing newest segment, then every
        // init/key piece a request waits on; oldest wait first.
        let mut blocked: Vec<(usize, Instant)> = Vec::new();
        for v in self.viewers.values() {
            if let Some(w) = v.waiting {
                if !self.pieces.contains_key(&w) {
                    blocked.push((w, v.wait_since));
                }
            }
        }
        for (&i, &(since, _)) in self.aux.iter() {
            if !self.pieces.contains_key(&i) {
                blocked.push((i, since));
            }
        }
        blocked.sort_by_key(|&(_, since)| since);
        if let Some(&(i, _)) = blocked.first() {
            return Some(i);
        }

        if positions.is_empty() {
            return None; // nobody watches: fetch nothing
        }
        for &pos in &positions {
            let mut budget = 0.0;
            for i in pos..list.pieces.len() {
                let p = &list.pieces[i];
                if !p.is_segment() {
                    continue;
                }
                // The init and key pieces a segment uses come first.
                for dep in [p.map(), p.key_index()] {
                    if let Some(dep) = dep {
                        if !self.pieces.contains_key(&dep) {
                            return Some(dep);
                        }
                    }
                }
                if !self.pieces.contains_key(&i) {
                    let room = self.cached_seg_bytes as f64 + self.est(i)
                        <= (self.ahead + self.back) as f64;
                    if i == pos || room || distance(i, &off, &positions) < keep {
                        return Some(i);
                    }
                    break;
                }
                budget += self.est(i);
                if budget > self.ahead as f64 {
                    break;
                }
            }
        }
        None
    }

    /// Sets the pull, starting and stopping the shared clock on the
    /// null/non-null transitions (the Dart `_pull` setter).
    fn set_pull(&mut self, p: Option<PiecePull>) {
        let had = self.pull.is_some();
        let has = p.is_some();
        if had != has {
            if has {
                self.clock.start();
            } else {
                self.clock.stop();
            }
        }
        self.pull = p;
    }

    /// Takes the pull in flight, stopping the clock if there was one.
    fn take_pull(&mut self) -> Option<PiecePull> {
        let p = self.pull.take();
        if p.is_some() {
            self.clock.stop();
        }
        p
    }
}

struct Offsets {
    first: usize,
    bytes: Vec<f64>,
}

/// How far piece `i` sits from viewers at `positions` over the offsets
/// `off` (Dart `_distance`); behind a viewer costs 4x (it was already
/// watched).
fn distance(i: usize, off: &Offsets, positions: &[usize]) -> f64 {
    let mut d = f64::INFINITY;
    let i = i - off.first;
    for &pos in positions {
        let pos = pos - off.first;
        let dist = if i >= pos {
            off.bytes[i] - off.bytes[pos]
        } else {
            (off.bytes[pos] - off.bytes[i]) * 4.0
        };
        d = d.min(dist);
    }
    d
}

/// Flood control for pull-failure logs, mirroring core `LogThrottle`
/// (`logging.dart`); switch to `starsync_core::logging` when it lands.
/// At most [`burst`](LogThrottle::burst) lines per key in each 30 s window;
/// the next line let through says how many were dropped.
struct LogThrottle {
    burst: usize,
    window: Duration,
    keys: HashMap<String, ThrottleState>,
}

#[derive(Clone, Copy)]
struct ThrottleState {
    start: Instant,
    count: usize,
    dropped: usize,
}

impl LogThrottle {
    fn new(burst: usize) -> Self {
        LogThrottle {
            burst,
            window: Duration::from_secs(30),
            keys: HashMap::new(),
        }
    }

    /// `None` to drop the line; else what to put before it: `''` or
    /// `(12 more like this dropped) `.
    fn allow(&mut self, key: &str) -> Option<String> {
        let now = Instant::now();
        if let Some(k) = self.keys.get_mut(key) {
            if now.duration_since(k.start) < self.window {
                if k.count < self.burst {
                    k.count += 1;
                    return Some(String::new());
                }
                k.dropped += 1;
                return None;
            }
        }
        let dropped = self.keys.remove(key).map(|k| k.dropped).unwrap_or(0);
        self.keys.insert(
            key.to_string(),
            ThrottleState {
                start: now,
                count: 1,
                dropped: 0,
            },
        );
        if self.keys.len() > 500 {
            if let Some(first) = self.keys.keys().next().cloned() {
                self.keys.remove(&first);
            }
        }
        Some(if dropped > 0 {
            format!("({dropped} more like this dropped) ")
        } else {
            String::new()
        })
    }
}

/// Shared between the handle clones and the filler task.
struct PieceShared {
    inner: Mutex<Inner>,
    /// Wakes the filler (the Dart `_kick` completer).
    kick: Notify,
    /// Marks the feed's first connect (or disposal), for [`PieceBuffer::ready`]
    /// (the Dart `_ready` completer).
    ready_tx: watch::Sender<bool>,
    ready_rx: watch::Receiver<bool>,
    wait_limit: Duration,
    next_id: NextId,
    filler_spawned: AtomicBool,
}

/// The server side of a pieces track: whole pieces by index, one pull per
/// piece, served to any number of viewers. See the module docs.
#[derive(Clone)]
pub struct PieceBuffer {
    s: Arc<PieceShared>,
}

/// A request may be dropped at any await when the HTTP reader seeks away.
struct PieceRequest<'a> {
    buffer: &'a PieceBuffer,
    viewer: &'a str,
    index: usize,
    shape: u64,
    segment: bool,
    cached: bool,
    wait_epoch: u64,
}

impl Drop for PieceRequest<'_> {
    fn drop(&mut self) {
        let mut g = self.buffer.s.inner.lock();
        if g.shape != self.shape {
            return;
        }
        if let Some(v) = g.viewers.get_mut(self.viewer) {
            v.open -= 1;
            v.last_active = Instant::now();
            if self.segment
                && !self.cached
                && v.wait_epoch == self.wait_epoch
                && v.waiting == Some(self.index)
            {
                v.waiting_count -= 1;
                if v.waiting_count == 0 {
                    v.waiting = None;
                }
            }
        }
        if !self.segment
            && !self.cached
            && let Some((_, count)) = g.aux.get_mut(&self.index)
        {
            *count -= 1;
            if *count == 0 {
                g.aux.remove(&self.index);
            }
        }
        if let Some(waiters) = g.waiters.get_mut(&self.index) {
            waiters.retain(|tx| !tx.is_closed());
            if waiters.is_empty() {
                g.waiters.remove(&self.index);
            }
        }
    }
}

/// Builder for [`PieceBuffer`] (the Dart constructor's named parameters).
pub struct PieceBufferBuilder {
    ahead: u64,
    back: u64,
    wait_limit: Duration,
    rate: f64,
    next_id: Option<NextId>,
}

impl PieceBufferBuilder {
    /// Read-ahead budget in bytes (`RelayConstants.relayAheadBytes`).
    pub fn ahead(mut self, ahead: u64) -> Self {
        self.ahead = ahead;
        self
    }

    /// Keep-behind budget in bytes (`RelayConstants.relayBackBytes`).
    pub fn back(mut self, back: u64) -> Self {
        self.back = back;
        self
    }

    /// How long a viewer request waits for its piece (Dart `waitLimit`).
    pub fn wait_limit(mut self, wait_limit: Duration) -> Self {
        self.wait_limit = wait_limit;
        self
    }

    /// Bytes per second assumed before any segment has arrived (4 Mbit/s
    /// video; the relay passes 160 kbit/s = 20000 for audio tracks).
    pub fn rate(mut self, rate: f64) -> Self {
        self.rate = rate;
        self
    }

    /// Shared pull-id generator (Dart `nextId`); default: a private counter.
    pub fn next_id(mut self, next_id: NextId) -> Self {
        self.next_id = Some(next_id);
        self
    }

    fn default_ids() -> (watch::Sender<bool>, watch::Receiver<bool>) {
        watch::channel(false)
    }

    /// Builds the buffer.
    pub fn build(self) -> PieceBuffer {
        let (ready_tx, ready_rx) = Self::default_ids();
        PieceBuffer {
            s: Arc::new(PieceShared {
                inner: Mutex::new(Inner {
                    ahead: self.ahead,
                    back: self.back,
                    rate: self.rate,
                    feed: None,
                    list: None,
                    playlist: None,
                    pieces: HashMap::new(),
                    sizes: HashMap::new(),
                    known_secs: 0.0,
                    known_bytes: 0,
                    cached_seg_bytes: 0,
                    shape: 0,
                    waiters: HashMap::new(),
                    aux: HashMap::new(),
                    viewers: HashMap::new(),
                    clock: FeedClock::default(),
                    pull: None,
                    bytes_from_feed: 0,
                    bytes_to_viewers: 0,
                    retry_at: None,
                    failures: 0,
                    disposed: false,
                    throttle: LogThrottle::new(3),
                }),
                kick: Notify::new(),
                ready_tx,
                ready_rx,
                wait_limit: self.wait_limit,
                next_id: self.next_id.unwrap_or_else(counter),
                filler_spawned: AtomicBool::new(false),
            }),
        }
    }
}

impl Default for PieceBufferBuilder {
    fn default() -> Self {
        PieceBufferBuilder {
            ahead: RELAY_AHEAD_BYTES,
            back: RELAY_BACK_BYTES,
            wait_limit: Duration::from_secs(RELAY_WAIT_SECS),
            rate: 500_000.0,
            next_id: None,
        }
    }
}

impl PieceBuffer {
    /// A builder with the Dart defaults (`RelayConstants` budgets, 60 s
    /// wait limit, 500000 B/s estimate, private pull ids).
    pub fn builder() -> PieceBufferBuilder {
        PieceBufferBuilder::default()
    }

    /// A buffer with the Dart defaults.
    pub fn new() -> Self {
        Self::builder().build()
    }

    /// A buffer with the Dart defaults and a shared pull-id generator.
    pub fn with_next_id(next_id: NextId) -> Self {
        Self::builder().next_id(next_id).build()
    }

    fn wake(&self) {
        self.s.kick.notify_one();
    }

    fn mark_ready(&self) {
        let _ = self.s.ready_tx.send_if_modified(|v| {
            if *v {
                false
            } else {
                *v = true;
                true
            }
        });
    }

    /// Attaches a (re)connected feed for a track of `list`'s shape. A
    /// different shape means different content: the buffer starts over.
    /// Must run inside a tokio runtime (it starts the filler task).
    pub fn attach(&self, feed: Arc<dyn RelayFeed>, list: RelayPieceList) {
        let start_filler;
        {
            let mut g = self.s.inner.lock();
            if g.disposed {
                return;
            }
            let changed = match &g.list {
                Some(old) => !old.same_shape(&list),
                None => false,
            };
            if changed {
                let old_len = g.list.as_ref().map(|l| l.pieces.len()).unwrap_or(0);
                tracing::info!(
                    "relay source changed pieces {} -> {}, dropping buffer",
                    old_len,
                    list.pieces.len()
                );
                g.pieces.clear();
                g.sizes.clear();
                g.known_secs = 0.0;
                g.known_bytes = 0;
                g.shape = g.shape.wrapping_add(1);
                g.waiters.clear();
                g.viewers.clear();
                g.aux.clear();
            }
            g.list = Some(Arc::new(list));
            g.playlist = None;
            g.feed = Some(feed);
            let _ = g.take_pull();
            start_filler = !self.s.filler_spawned.swap(true, Ordering::SeqCst);
        }
        self.mark_ready();
        if start_filler {
            tokio::spawn(filler(self.clone()));
        }
        self.wake();
    }

    /// The feed went away; buffered pieces keep serving.
    pub fn detach(&self, feed: &Arc<dyn RelayFeed>) {
        {
            let mut g = self.s.inner.lock();
            let same = matches!(&g.feed, Some(f) if Arc::ptr_eq(f, feed));
            if !same {
                return;
            }
            g.feed = None;
            let _ = g.take_pull();
        }
        self.wake();
    }

    /// Drops everything and ends waiting viewers with `None`.
    pub fn dispose(&self) {
        {
            let mut g = self.s.inner.lock();
            g.disposed = true;
            g.feed = None;
            let _ = g.take_pull();
            g.pieces.clear();
            let waiters = std::mem::take(&mut g.waiters);
            for list in waiters.into_values() {
                for tx in list {
                    let _ = tx.send(());
                }
            }
        }
        self.mark_ready();
        self.wake();
    }

    // ------------------------------------------------------------ feed input

    /// Chunk of the pull `id`, in order (Dart `feedBytes`).
    pub fn feed_bytes(&self, id: u64, data: &[u8]) {
        // Retained-piece eviction cannot bound a pull that never ends.
        self.feed_bounded(id, data, 64 << 20);
    }

    fn feed_bounded(&self, id: u64, data: &[u8], limit: usize) {
        let mut g = self.s.inner.lock();
        if g.disposed {
            return;
        }
        let Some(pull) = g.pull.as_ref().filter(|pull| pull.id == id) else {
            return;
        };
        if data.len() > limit.saturating_sub(pull.buf.len()) {
            let feed = g.feed.clone();
            g.take_pull();
            g.failures += 1;
            g.retry_at = Some(Instant::now() + relay_retry_delay(i64::from(g.failures)));
            drop(g);
            if let Some(feed) = feed {
                feed.cancel(id);
            }
            self.wake();
            return;
        }
        // Reserve on the first chunk only. Bound speculative capacity by
        // observed bytes so a tiny piece cannot pin a large estimate.
        let reserve = if pull.buf.is_empty() {
            (g.est(pull.piece) as usize).min(data.len().saturating_mul(2)).min(limit)
        } else {
            0
        };
        let n = data.len() as u64;
        if let Some(feed) = g.feed.clone() {
            feed.arrived(id, n);
        }
        g.bytes_from_feed += n;
        if let Some(pl) = g.pull.as_mut() {
            pl.buf.reserve(reserve);
            pl.buf.extend_from_slice(data);
        }
    }

    /// The pull `id` is whole (Dart `feedEnd`): the piece goes in, its
    /// waiters read on, the backoff resets.
    pub fn feed_end(&self, id: u64) {
        let woke = {
            let mut g = self.s.inner.lock();
            if g.disposed {
                false
            } else {
                let matches = g.pull.as_ref().is_some_and(|pl| pl.id == id);
                if !matches {
                    false
                } else {
                    let mut pl = g.take_pull().expect("pull checked above");
                    g.failures = 0;
                    let data = std::mem::take(&mut pl.buf).freeze();
                    let i = pl.piece;
                    let n = data.len() as u64;
                    g.pieces.insert(i, data);
                    if let Some(list) = g.list.clone() {
                        let p = &list.pieces[i];
                        if p.is_segment() && !g.sizes.contains_key(&i) {
                            g.known_secs += p.d();
                            g.known_bytes += n;
                        }
                    }
                    g.sizes.insert(i, n);
                    if let Some(waiters) = g.waiters.remove(&i) {
                        for tx in waiters {
                            let _ = tx.send(());
                        }
                    }
                    true
                }
            }
        };
        if woke {
            self.wake();
        }
    }

    /// The pull `id` failed (Dart `feedFail`): back off, then retry.
    pub fn feed_fail(&self, id: u64, reason: &str) {
        let woke = {
            let mut g = self.s.inner.lock();
            let matches = g.pull.as_ref().is_some_and(|pl| pl.id == id);
            if !matches {
                false
            } else {
                let _ = g.take_pull();
                g.failures += 1;
                let delay = relay_retry_delay(i64::from(g.failures));
                g.retry_at = Some(Instant::now() + delay);
                let pass = g.throttle.allow("piece-pull");
                if let Some(prefix) = pass {
                    tracing::warn!(
                        "{}relay piece pull {} failed ({} in a row, next in {} ms): {}",
                        prefix,
                        id,
                        g.failures,
                        delay.as_millis() as u64,
                        reason
                    );
                }
                true
            }
        };
        if woke {
            self.wake();
        }
    }

    // ------------------------------------------------------------- scheduling

    async fn sleep(&self, limit: Duration) {
        let _ = tokio::time::timeout(limit, self.s.kick.notified()).await;
    }

    // ---------------------------------------------------------------- viewers

    /// Waits for the track's shape (the feed's first connect), up to the
    /// wait limit (Dart `ready`).
    pub async fn ready(&self) -> bool {
        {
            let g = self.s.inner.lock();
            if g.list.is_some() {
                return true;
            }
        }
        let mut rx = self.s.ready_rx.clone();
        let _ = tokio::time::timeout(self.s.wait_limit, rx.changed()).await;
        let g = self.s.inner.lock();
        g.list.is_some() && !g.disposed
    }

    /// `viewer` opened the playlist: a new viewer starts at the first
    /// segment, so its first pieces are fetched before it asks.
    pub fn opened(&self, viewer: &str) {
        {
            let mut g = self.s.inner.lock();
            let Some(list) = g.list.clone() else { return };
            let v = g
                .viewers
                .entry(viewer.to_string())
                .or_insert_with(Viewer::new);
            if v.pos.is_none() {
                v.pos = list.pieces.iter().position(|p| p.is_segment());
            }
            v.last_active = Instant::now();
        }
        self.wake();
    }

    /// Piece `index` for `viewer`, once it is in; `None` when it does not
    /// arrive within the wait limit (or the buffer is gone). A segment
    /// request makes `index` the viewer's position; a superseded request
    /// still gets its piece but no longer drives the feed.
    pub async fn piece(&self, viewer: &str, index: usize) -> Option<Bytes> {
        let request = {
            let mut g = self.s.inner.lock();
            let list = g.list.clone()?;
            if index >= list.pieces.len() {
                return None;
            }
            let segment = list.pieces[index].is_segment();
            let now = Instant::now();
            let cached = g.pieces.contains_key(&index);
            let v = g
                .viewers
                .entry(viewer.to_string())
                .or_insert_with(Viewer::new);
            v.open += 1;
            v.last_active = now;
            let mut wait_epoch = 0;
            if segment {
                v.pos = Some(index);
                if cached || v.waiting != Some(index) {
                    v.wait_epoch = v.wait_epoch.wrapping_add(1);
                    v.waiting_count = 0;
                    v.wait_since = now;
                }
                wait_epoch = v.wait_epoch;
                v.waiting = (!cached).then_some(index);
                v.waiting_count += usize::from(!cached);
            } else if !cached {
                g.aux.entry(index).or_insert((now, 0)).1 += 1;
            }
            // A pull nobody waits on gives way to this one at once.
            if !g.pieces.contains_key(&index) {
                let gives_way = match g.pull.as_ref() {
                    Some(pl) => pl.piece != index && !g.waited(pl.piece),
                    None => false,
                };
                if gives_way {
                    let cancelled = g.take_pull().map(|pl| pl.id);
                    if let (Some(id), Some(feed)) = (cancelled, g.feed.clone()) {
                        feed.cancel(id);
                    }
                }
            }
            PieceRequest {
                buffer: self,
                viewer,
                index,
                shape: g.shape,
                segment,
                cached,
                wait_epoch,
            }
        };
        self.wake();

        let deadline = Instant::now() + self.s.wait_limit;
        let mut pending = None;
        loop {
            {
                let mut g = self.s.inner.lock();
                if g.shape != request.shape || g.disposed {
                    return None;
                }
                if let Some(b) = g.pieces.get(&index) {
                    return Some(b.clone());
                }
                if Instant::now() >= deadline {
                    return None;
                }
                if pending.is_none() {
                    let (tx, rx) = oneshot::channel();
                    g.waiters.entry(index).or_default().push(tx);
                    pending = Some(rx);
                }
            }
            // Keep one registration across polling timeouts. The receiver
            // drops before the request guard, which prunes its sender.
            let wait = WAIT_POLL.min(deadline.saturating_duration_since(Instant::now()));
            if tokio::time::timeout(wait, pending.as_mut().unwrap())
                .await
                .is_ok()
            {
                pending = None;
            }
        }
    }

    // ----------------------------------------------------------------- status

    /// The media playlist viewers open (see `RelayPieceList.playlist`),
    /// cached until the next `attach`.
    pub fn playlist(&self) -> Option<String> {
        let mut g = self.s.inner.lock();
        if let Some(p) = &g.playlist {
            return Some(p.clone());
        }
        let text = g.list.as_ref().map(|l| l.playlist())?;
        g.playlist = Some(text.clone());
        Some(text)
    }

    /// The track's shape, once the feed has connected.
    pub fn list(&self) -> Option<Arc<RelayPieceList>> {
        self.s.inner.lock().list.clone()
    }

    /// The track's average bytes per second from the segments in so far;
    /// `None` before a minute of it has arrived.
    pub fn bytes_per_sec(&self) -> Option<f64> {
        self.s.inner.lock().bytes_per_sec()
    }

    /// A pull is in flight and the track's shape is known.
    pub fn live(&self) -> bool {
        let g = self.s.inner.lock();
        g.feed.is_some() && g.list.is_some()
    }

    /// Bytes held in cached pieces.
    pub fn cached_bytes(&self) -> u64 {
        let g = self.s.inner.lock();
        g.pieces.values().map(|p| p.len() as u64).sum()
    }

    /// Bytes the feed sent so far.
    pub fn bytes_from_feed(&self) -> u64 {
        self.s.inner.lock().bytes_from_feed
    }

    /// Bytes served to viewers so far.
    pub fn bytes_to_viewers(&self) -> u64 {
        self.s.inner.lock().bytes_to_viewers
    }

    /// Route hook for Range-inside-piece answers: accounts the served
    /// slice's bytes (the Dart route adds to `bytesToViewers` itself).
    pub fn add_bytes_to_viewers(&self, n: u64) {
        self.s.inner.lock().bytes_to_viewers += n;
    }

    /// Read-ahead budget in bytes.
    pub fn ahead(&self) -> u64 {
        self.s.inner.lock().ahead
    }

    /// Keep-behind budget in bytes.
    pub fn back(&self) -> u64 {
        self.s.inner.lock().back
    }

    /// Sets the budgets (the relay splits a media's budget by bitrate).
    pub fn set_budget(&self, ahead: u64, back: u64) {
        let mut g = self.s.inner.lock();
        g.ahead = ahead;
        g.back = back;
    }

    /// Bytes per second assumed before any segment has arrived.
    pub fn rate(&self) -> f64 {
        self.s.inner.lock().rate
    }

    /// Sets the pre-measurement bitrate estimate.
    pub fn set_rate(&self, rate: f64) {
        self.s.inner.lock().rate = rate;
    }

    /// The shared feed clock (the tracks of a media share one).
    pub fn clock(&self) -> FeedClock {
        self.s.inner.lock().clock.clone()
    }

    /// Replaces the shared feed clock.
    pub fn set_clock(&self, clock: FeedClock) {
        self.s.inner.lock().clock = clock;
    }
}

impl Default for PieceBuffer {
    fn default() -> Self {
        Self::new()
    }
}

/// The fill loop (Dart `_filler`): while the buffer lives, start the next
/// pull whenever the feed is up, nothing is in flight, the backoff has
/// passed and a piece is missing.
async fn filler(buf: PieceBuffer) {
    enum Next {
        Idle,
        Wait(Duration),
        Pull {
            feed: Arc<dyn RelayFeed>,
            id: u64,
            piece: usize,
        },
        Exit,
    }
    loop {
        let next = {
            let mut g = buf.s.inner.lock();
            if g.disposed {
                Next::Exit
            } else if g.feed.is_none() || g.pull.is_some() || g.list.is_none() {
                Next::Idle
            } else {
                let now = Instant::now();
                if let Some(retry) = g.retry_at.filter(|&r| r > now) {
                    Next::Wait(retry.duration_since(now))
                } else {
                    g.retry_at = None;
                    match g.next_missing() {
                        None => Next::Idle,
                        Some(piece) => {
                            let id = (buf.s.next_id)();
                            g.set_pull(Some(PiecePull {
                                id,
                                piece,
                                buf: BytesMut::new(),
                            }));
                            let feed = g.feed.clone().expect("feed checked above");
                            Next::Pull { feed, id, piece }
                        }
                    }
                }
            }
        };
        match next {
            Next::Exit => break,
            Next::Idle => buf.sleep(FILLER_IDLE).await,
            Next::Wait(wait) => buf.sleep(wait).await,
            Next::Pull { feed, id, piece } => feed.pull_piece(id, piece as u64),
        }
    }
}

#[async_trait]
impl TrackBuffer for PieceBuffer {
    fn ahead(&self) -> u64 {
        self.s.inner.lock().ahead
    }

    fn set_ahead(&self, ahead: u64) {
        self.s.inner.lock().ahead = ahead;
    }

    fn back(&self) -> u64 {
        self.s.inner.lock().back
    }

    fn set_back(&self, back: u64) {
        self.s.inner.lock().back = back;
    }

    fn live(&self) -> bool {
        PieceBuffer::live(self)
    }

    fn cached_bytes(&self) -> u64 {
        PieceBuffer::cached_bytes(self)
    }

    fn bytes_from_feed(&self) -> u64 {
        PieceBuffer::bytes_from_feed(self)
    }

    fn bytes_to_viewers(&self) -> u64 {
        PieceBuffer::bytes_to_viewers(self)
    }

    fn add_bytes_to_viewers(&self, n: u64) {
        PieceBuffer::add_bytes_to_viewers(self, n);
    }

    fn clock(&self) -> FeedClock {
        PieceBuffer::clock(self)
    }

    fn set_clock(&self, clock: FeedClock) {
        PieceBuffer::set_clock(self, clock);
    }

    async fn ready(&self) -> bool {
        PieceBuffer::ready(self).await
    }

    fn detach(&self, feed: Arc<dyn RelayFeed>) {
        PieceBuffer::detach(self, &feed);
    }

    fn dispose(&self) {
        PieceBuffer::dispose(self);
    }

    fn feed_bytes(&self, id: u64, data: Bytes) {
        PieceBuffer::feed_bytes(self, id, &data);
    }

    fn feed_end(&self, id: u64) {
        PieceBuffer::feed_end(self, id);
    }

    fn feed_fail(&self, id: u64, reason: &str) {
        PieceBuffer::feed_fail(self, id, reason);
    }
}

#[cfg(test)]
mod offset_tests {
    use super::*;
    use starsync_core::relay_pieces::RelayPiece;

    #[test]
    fn segment_distance_and_budget_ignore_init_and_keep_waited_pieces() {
        let buf = PieceBuffer::new();
        let mut g = buf.s.inner.lock();
        let mut pieces = vec![RelayPiece::segment(2., None, None, None, false); 5];
        pieces[0] = RelayPiece::init();
        let list = Arc::new(RelayPieceList::new(pieces));
        g.list = Some(list.clone());
        for i in 0..5 {
            g.pieces.insert(i, Bytes::from_static(b"1234"));
            g.sizes.insert(i, 4);
        }
        let off = g.offsets(&list, &[2]);
        g.ahead = 16;
        g.back = 0;
        assert_eq!(g.evict(&off, &[2]), 16.);
        assert_eq!(g.cached_seg_bytes, 16);
        g.ahead = 12;
        let mut viewer = Viewer::new();
        viewer.waiting = Some(1);
        g.viewers.insert("viewer".into(), viewer);
        assert_eq!(g.evict(&off, &[2]), 4.);
        assert_eq!(g.cached_seg_bytes, 12);
        assert!(g.pieces.contains_key(&0) && g.pieces.contains_key(&1));
        assert!(!g.pieces.contains_key(&4));
    }

    #[test]
    fn oversized_piece_discards_partial_bytes_and_ignores_late_end() {
        let buf = PieceBuffer::new();
        buf.s.inner.lock().set_pull(Some(PiecePull { id: 9, piece: 0, buf: BytesMut::new() }));
        buf.feed_bounded(9, b"data", 4);
        assert!(buf.s.inner.lock().pull.is_some());
        buf.feed_bounded(9, b"x", 4);
        buf.feed_end(9);
        let g = buf.s.inner.lock();
        assert!(g.pull.is_none() && g.pieces.is_empty() && g.retry_at.is_some());
    }

    #[tokio::test]
    async fn cancelled_piece_requests_release_only_their_own_waits() {
        let buf = PieceBuffer::new();
        buf.s.inner.lock().list = Some(Arc::new(RelayPieceList::new(vec![
            RelayPiece::init(),
            RelayPiece::segment(2., None, None, None, false),
        ])));
        for index in [0, 1] {
            let mut first = Box::pin(buf.piece("a", index));
            let mut second = Box::pin(buf.piece("a", index));
            assert!(futures_util::poll!(&mut first).is_pending());
            assert!(futures_util::poll!(&mut second).is_pending());
            drop(first);
            {
                let g = buf.s.inner.lock();
                assert_eq!(g.viewers["a"].open, 1);
                assert!(g.waited(index));
                assert_eq!(g.waiters[&index].len(), 1);
            }
            drop(second);
            let g = buf.s.inner.lock();
            assert_eq!(g.viewers["a"].open, 0);
            assert!(!g.waited(index));
            assert!(g.waiters.is_empty());
        }
    }

    #[tokio::test]
    async fn dropping_a_superseded_seek_does_not_clear_the_return_seek() {
        let buf = PieceBuffer::new();
        let segment = RelayPiece::segment(2., None, None, None, false);
        buf.s.inner.lock().list = Some(Arc::new(RelayPieceList::new(vec![segment; 2])));
        let mut first = Box::pin(buf.piece("a", 0));
        let mut away = Box::pin(buf.piece("a", 1));
        let mut back = Box::pin(buf.piece("a", 0));
        assert!(futures_util::poll!(&mut first).is_pending());
        assert!(futures_util::poll!(&mut away).is_pending());
        assert!(futures_util::poll!(&mut back).is_pending());
        drop(first);
        drop(away);
        assert!(buf.s.inner.lock().waited(0));
        drop(back);
        assert!(!buf.s.inner.lock().waited(0));
    }

    #[test]
    fn distances_use_only_the_active_span_and_next_segment() {
        let buf = PieceBuffer::new();
        let mut inner = buf.s.inner.lock();
        let mut pieces = vec![RelayPiece::segment(2., None, None, None, false); 16_384];
        pieces[0] = RelayPiece::init();
        pieces[8002] = RelayPiece::key();
        let list = Arc::new(RelayPieceList::new(pieces));
        inner.list = Some(list.clone());
        inner.pieces.insert(0, Bytes::new());
        inner.pieces.insert(8001, Bytes::new());
        inner.sizes.insert(8000, 50);
        inner.sizes.insert(8001, 70);
        inner.sizes.insert(8002, 16);
        let offsets = inner.offsets(&list, &[8000]);
        assert_eq!(offsets.first, 8000);
        assert_eq!(offsets.bytes, [0., 50., 120., 136.]);
        assert_eq!(distance(8003, &offsets, &[8000]), 136.);
        assert_eq!(distance(8000, &offsets, &[8001]), 200.);
    }
}
