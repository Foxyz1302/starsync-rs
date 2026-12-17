// Vendored from the MIT-licensed rustysync Starsync port (poland4000); see NOTICE.md.
// Upstream: crates/starsync-server/tests/piece_buffer_parity.rs
#![allow(clippy::all)]
//! Parity tests for `piece_buffer.rs` against the Dart
//! `packages/server/lib/src/piece_buffer.dart` behavior (see
//! `packages/server/test/relay_test.dart` for the end-to-end counterparts,
//! which live with the relay route ports).
//!
//! Assumed external APIs (see the seams documented in `piece_buffer.rs`):
//! - `starsync_core::relay_pieces`: `RelayPieceList::with_seq(pieces, seq as i64)`,
//!   `RelayPiece::segment(d)` / `::init()` / `::key()` with public
//!   `map` / `key` / `iv` / `disc` fields, `same_shape`, `playlist`.
//! - `starsync_server::relay_buffer`: `RelayFeed`
//!   (`pull` / `pull_piece` / `cancel` / `arrived`) and
//!   `relay_retry_delay(failures) -> Duration`.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use bytes::Bytes;
use parking_lot::Mutex;

use starsync_core::relay_pieces::{RelayPiece, RelayPieceList};

use starsync_server::piece_buffer::PieceBuffer;
use starsync_server::relay_buffer::{RelayFeed, relay_retry_delay};

// ---------------------------------------------------------------- helpers

fn seg(d: f64) -> RelayPiece {
    RelayPiece::segment(d, None, None, None, false)
}

fn seg_map(d: f64, map: usize) -> RelayPiece {
    RelayPiece::segment(d, Some(map), None, None, false)
}

fn seg_map_key(d: f64, map: usize, key: usize) -> RelayPiece {
    RelayPiece::segment(d, Some(map), Some(key), None, false)
}

fn init_piece() -> RelayPiece {
    RelayPiece::init()
}

fn key_piece() -> RelayPiece {
    RelayPiece::key()
}

fn make_list(pieces: Vec<RelayPiece>, seq: usize) -> RelayPieceList {
    RelayPieceList::with_seq(pieces, seq as i64)
}

fn blob(len: usize, fill: u8) -> Vec<u8> {
    vec![fill; len]
}

async fn until_secs(mut cond: impl FnMut() -> bool, what: &str, secs: u64) {
    let deadline = Instant::now() + Duration::from_secs(secs);
    while !cond() {
        if Instant::now() >= deadline {
            panic!("timed out waiting for {what}");
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

async fn until(cond: impl FnMut() -> bool, what: &str) {
    until_secs(cond, what, 5).await;
}

/// A pieces track from memory; it logs the pieces pulled, the cancels, and
/// can fail every pull while `fail` is set (an upstream dropping every
/// connection).
#[derive(Clone)]
struct FakeFeed {
    buf: PieceBuffer,
    state: Arc<Mutex<FeedState>>,
}

#[derive(Default)]
struct FeedState {
    pulls: Vec<(u64, usize)>,
    times: Vec<(u64, usize, Instant)>,
    cancels: Vec<u64>,
    served: HashSet<u64>,
    data: HashMap<usize, Vec<u8>>,
    fail: bool,
}

impl FeedState {
    fn unserved(&self) -> usize {
        self.pulls
            .iter()
            .filter(|(id, _)| !self.served.contains(id))
            .count()
    }
}

impl FakeFeed {
    fn new(buf: &PieceBuffer, data: HashMap<usize, Vec<u8>>) -> Self {
        FakeFeed {
            buf: buf.clone(),
            state: Arc::new(Mutex::new(FeedState {
                data,
                ..FeedState::default()
            })),
        }
    }

    fn as_feed(&self) -> Arc<dyn RelayFeed> {
        Arc::new(self.clone())
    }

    fn fail(&self, fail: bool) {
        self.state.lock().fail = fail;
    }

    /// Serves the oldest pull whose bytes are still missing.
    fn serve_one(&self) -> Option<usize> {
        let (id, index, bytes) = {
            let mut s = self.state.lock();
            let (id, index) = s
                .pulls
                .iter()
                .find(|(id, _)| !s.served.contains(id))
                .copied()?;
            s.served.insert(id);
            let bytes = s.data.get(&index).cloned().unwrap_or_default();
            (id, index, bytes)
        };
        self.buf.feed_bytes(id, &bytes);
        self.buf.feed_end(id);
        Some(index)
    }

    /// Waits for [n] more pulls to appear and serves them oldest first.
    async fn drain(&self, n: usize) -> Vec<usize> {
        let mut served = Vec::new();
        for _ in 0..n {
            until(
                || self.state.lock().unserved() > 0,
                "the filler to pull the next piece",
            )
            .await;
            if let Some(index) = self.serve_one() {
                served.push(index);
            }
        }
        served
    }

    fn pulls(&self) -> Vec<usize> {
        self.state.lock().pulls.iter().map(|&(_, i)| i).collect()
    }

    fn ids(&self) -> Vec<u64> {
        self.state.lock().pulls.iter().map(|&(id, _)| id).collect()
    }

    fn cancels(&self) -> Vec<u64> {
        self.state.lock().cancels.clone()
    }

    /// Times of the pulls of one piece index.
    fn times_of(&self, index: usize) -> Vec<Instant> {
        self.state
            .lock()
            .times
            .iter()
            .filter(|&(_, i, _)| *i == index)
            .map(|&(_, _, t)| t)
            .collect()
    }
}

impl RelayFeed for FakeFeed {
    fn pull(&self, _id: u64, _start: u64, _end: u64) {
        panic!("a pieces buffer must only ask for whole pieces");
    }

    fn pull_piece(&self, id: u64, index: u64) {
        let index = index as usize;
        let fail = {
            let mut s = self.state.lock();
            s.pulls.push((id, index));
            s.times.push((id, index, Instant::now()));
            s.fail
        };
        if fail {
            // A failed pull delivers nothing: it can never be served.
            self.state.lock().served.insert(id);
            self.buf.feed_fail(id, "upstream dropped the connection");
        }
    }

    fn cancel(&self, id: u64) {
        let mut s = self.state.lock();
        // A cancelled pull delivers nothing: it can never be served.
        s.served.insert(id);
        s.cancels.push(id);
    }

    fn arrived(&self, _id: u64, _n: u64) {}
}

fn plain(n: usize) -> RelayPieceList {
    make_list((0..n).map(|_| seg(6.0)).collect(), 0)
}

fn data_map(entries: &[(usize, usize, u8)]) -> HashMap<usize, Vec<u8>> {
    entries.iter().map(|&(i, n, f)| (i, blob(n, f))).collect()
}

// ----------------------------------------------------------------- tests

#[tokio::test]
async fn opened_prefetches_deps_and_first_segments_before_anyone_asks() {
    let ids = Arc::new(AtomicU64::new(100));
    let gen_ids = ids.clone();
    let buf = PieceBuffer::builder()
        .next_id(Arc::new(move || {
            gen_ids.fetch_add(1, Ordering::Relaxed) + 1
        }))
        .build();
    let shape = make_list(
        vec![
            init_piece(),
            key_piece(),
            seg_map_key(6.0, 0, 1),
            seg_map_key(6.0, 0, 1),
            seg_map_key(6.0, 0, 1),
        ],
        3,
    );
    let feed = FakeFeed::new(
        &buf,
        data_map(&[
            (0, 40, 1),
            (1, 50, 2),
            (2, 600, 3),
            (3, 700, 4),
            (4, 800, 5),
        ]),
    );
    let expected_playlist = shape.playlist();
    buf.attach(feed.as_feed(), shape);
    assert!(buf.ready().await, "ready once the shape is attached");

    // Opening the playlist puts the viewer at the first segment (2); its
    // init and key pieces (0, 1) come first, then the segments.
    buf.opened("v");
    let served = feed.drain(5).await;
    assert_eq!(served, vec![0, 1, 2, 3, 4], "init, key, then segments");
    assert_eq!(
        feed.ids(),
        vec![101, 102, 103, 104, 105],
        "shared id sequence"
    );

    // Everything is cached: a request answers at once, bytes accounted.
    assert_eq!(
        buf.piece("v", 4).await,
        Some(Bytes::from(blob(800, 5))),
        "a piece already in answers at once"
    );
    assert_eq!(buf.bytes_from_feed(), 40 + 50 + 600 + 700 + 800);
    assert_eq!(buf.playlist().as_deref(), Some(expected_playlist.as_str()));
}

#[tokio::test]
async fn fill_order_blocked_oldest_first_then_read_ahead_slowest_viewer_first() {
    // 600-byte pieces; ahead 1800, back 900 (limit 2700).
    let buf = PieceBuffer::builder().ahead(1800).back(900).build();
    let feed = FakeFeed::new(
        &buf,
        data_map(&[
            (0, 600, 1),
            (1, 600, 2),
            (2, 600, 3),
            (3, 600, 4),
            (4, 600, 5),
            (5, 600, 6),
        ]),
    );
    buf.attach(feed.as_feed(), plain(6));

    // Two blocked viewers; the older wait (a on piece 4) comes first.
    let a = tokio::spawn({
        let buf = buf.clone();
        async move { buf.piece("a", 4).await }
    });
    until(
        || feed.state.lock().pulls.len() == 1,
        "the first blocked piece to be pulled",
    )
    .await;
    let b = tokio::spawn({
        let buf = buf.clone();
        async move { buf.piece("b", 1).await }
    });
    tokio::time::sleep(Duration::from_millis(50)).await;

    assert_eq!(
        feed.drain(5).await,
        vec![4, 1, 2, 3, 5],
        "blocked oldest first, then read-ahead for the slowest viewer"
    );

    assert_eq!(
        a.await.unwrap(),
        Some(Bytes::from(blob(600, 5))),
        "a got piece 4"
    );
    assert_eq!(
        b.await.unwrap(),
        Some(Bytes::from(blob(600, 2))),
        "b got piece 1"
    );

    // Within the budget at the end, one segment evicted (the read-ahead of
    // the slowest viewer won the pull order; the tie between pieces 3 and 5
    // resolves one out).
    until(
        || buf.cached_bytes() == 4 * 600,
        "one of the five segments evicted",
    )
    .await;
}

#[tokio::test]
async fn eviction_behind_a_viewer_costs_4x() {
    // Pieces 1 (600 B) and 3 (1000 B) around a viewer at piece 2: piece 1
    // sits nearer in bytes (600 behind vs 1000 ahead) but its distance
    // counts 4x, so it is the one evicted.
    let buf = PieceBuffer::builder().ahead(1000).back(600).build();
    let shape = make_list(
        vec![
            init_piece(),
            seg_map(6.0, 0),
            seg_map(6.0, 0),
            seg_map(6.0, 0),
        ],
        0,
    );
    let feed = FakeFeed::new(
        &buf,
        data_map(&[(0, 50, 9), (1, 600, 1), (2, 600, 2), (3, 1000, 3)]),
    );
    buf.attach(feed.as_feed(), shape);

    let t1 = tokio::spawn({
        let buf = buf.clone();
        async move { buf.piece("v", 1).await }
    });
    assert_eq!(feed.drain(1).await, vec![1]);
    assert_eq!(
        t1.await.unwrap(),
        Some(Bytes::from(blob(600, 1))),
        "piece 1 served"
    );

    // The read-ahead needs the init piece the next segment depends on.
    assert_eq!(feed.drain(1).await, vec![0], "init dependency pulled");
    let t2 = tokio::spawn({
        let buf = buf.clone();
        async move { buf.piece("v", 2).await }
    });
    assert_eq!(feed.drain(1).await, vec![2]);
    assert_eq!(
        t2.await.unwrap(),
        Some(Bytes::from(blob(600, 2))),
        "piece 2 served"
    );

    // Read-ahead fills piece 3 (nearer than the next eviction would allow),
    // then the pass evicts the piece behind the viewer.
    assert_eq!(feed.drain(1).await, vec![3]);
    until(
        || buf.cached_bytes() == 50 + 600 + 1000,
        "the eviction to settle",
    )
    .await;

    assert_eq!(
        buf.piece("x", 2).await,
        Some(Bytes::from(blob(600, 2))),
        "kept: piece 2 (the viewer's segment)"
    );
    assert_eq!(
        buf.piece("x", 3).await,
        Some(Bytes::from(blob(1000, 3))),
        "kept: piece 3 (ahead, though farther in bytes)"
    );
    assert_eq!(
        buf.piece("x", 0).await,
        Some(Bytes::from(blob(50, 9))),
        "kept: the init piece"
    );
    assert_eq!(
        buf.cached_bytes(),
        50 + 600 + 1000,
        "piece 1 evicted: behind costs 4x"
    );
    assert_eq!(
        buf.bytes_per_sec(),
        None,
        "18 s of segments is under a minute"
    );
}

#[tokio::test]
async fn init_and_key_pieces_survive_eviction() {
    let buf = PieceBuffer::builder().ahead(2400).back(1200).build();
    let shape = make_list(
        vec![
            init_piece(),
            key_piece(),
            seg_map_key(6.0, 0, 1),
            seg_map_key(6.0, 0, 1),
            seg_map_key(6.0, 0, 1),
            seg_map_key(6.0, 0, 1),
            seg_map_key(6.0, 0, 1),
            seg_map_key(6.0, 0, 1),
        ],
        0,
    );
    let feed = FakeFeed::new(
        &buf,
        data_map(&[
            (0, 100, 1),
            (1, 100, 2),
            (2, 700, 3),
            (3, 700, 4),
            (4, 700, 5),
            (5, 700, 6),
            (6, 700, 7),
            (7, 700, 8),
        ]),
    );
    buf.attach(feed.as_feed(), shape);

    // A viewer at piece 2; the deps (init, key) and read-ahead follow.
    let t = tokio::spawn({
        let buf = buf.clone();
        async move { buf.piece("v", 2).await }
    });
    feed.drain(6).await; // 2 (blocked), then 0, 1 (deps), 3, 4, 5 (read-ahead within budget)
    assert_eq!(t.await.unwrap(), Some(Bytes::from(blob(700, 3))));

    // Jump to the last segment; the read-ahead stops at the budget.
    let t7 = tokio::spawn({
        let buf = buf.clone();
        async move { buf.piece("v", 7).await }
    });
    assert_eq!(
        feed.drain(1).await,
        vec![7],
        "the blocked last segment comes first"
    );
    assert_eq!(t7.await.unwrap(), Some(Bytes::from(blob(700, 8))));

    until(
        || buf.cached_bytes() == 100 + 100 + 5 * 700,
        "the eviction to settle",
    )
    .await;
    assert_eq!(
        feed.pulls(),
        vec![2, 0, 1, 3, 4, 5, 7],
        "the blocked segment first, then its init and key, then read-ahead"
    );
    assert_eq!(
        buf.piece("x", 0).await,
        Some(Bytes::from(blob(100, 1))),
        "the init piece is kept"
    );
    assert_eq!(
        buf.piece("x", 1).await,
        Some(Bytes::from(blob(100, 2))),
        "the key piece is kept"
    );
    assert_eq!(
        buf.cached_bytes(),
        100 + 100 + 5 * 700,
        "the farthest segment evicted"
    );
}

#[tokio::test]
async fn a_pull_nobody_waits_on_gives_way_to_a_blocked_viewer() {
    let buf = PieceBuffer::builder().ahead(1 << 20).back(1 << 20).build();
    let feed = FakeFeed::new(
        &buf,
        data_map(&[
            (0, 600, 1),
            (1, 600, 2),
            (2, 600, 3),
            (3, 600, 4),
            (4, 600, 5),
        ]),
    );
    buf.attach(feed.as_feed(), plain(5));

    // A playlist opener drives read-ahead: pieces 0, 1, then 2 (in flight).
    buf.opened("v");
    assert_eq!(feed.drain(2).await, vec![0, 1]);
    until(
        || feed.state.lock().pulls.len() == 3,
        "the third pull (piece 2) to start",
    )
    .await;

    // A blocked viewer preempts the unwaited pull of piece 2 at once.
    let w = tokio::spawn({
        let buf = buf.clone();
        async move { buf.piece("w", 4).await }
    });
    until_secs(
        || feed.state.lock().cancels.len() == 1,
        "the preempting cancel",
        2,
    )
    .await;
    let cancelled = feed.cancels()[0];
    assert_eq!(
        feed.state.lock().pulls[2].0,
        cancelled,
        "the pull nobody waits on (piece 2) was cancelled"
    );

    assert_eq!(
        feed.drain(1).await,
        vec![4],
        "the blocked viewer's piece next"
    );
    assert_eq!(w.await.unwrap(), Some(Bytes::from(blob(600, 5))));

    // The fill resumes: piece 2 again, then 3.
    assert_eq!(feed.drain(2).await, vec![2, 3]);
    assert_eq!(feed.pulls(), vec![0, 1, 2, 4, 2, 3]);
}

#[tokio::test]
async fn a_superseded_request_stops_holding_the_feed() {
    // Like mpv after a seek: the old request stays open, unread; the piece
    // it was waiting on is no longer fetched for it.
    let buf = PieceBuffer::builder()
        .ahead(1 << 20)
        .back(1 << 20)
        .wait_limit(Duration::from_millis(400))
        .build();
    let feed = FakeFeed::new(
        &buf,
        data_map(&[
            (0, 600, 1),
            (1, 600, 2),
            (2, 600, 3),
            (3, 600, 4),
            (4, 600, 5),
            (5, 600, 6),
        ]),
    );
    buf.attach(feed.as_feed(), plain(6));

    let old = tokio::spawn({
        let buf = buf.clone();
        async move { buf.piece("v", 1).await }
    });
    until(
        || feed.state.lock().pulls.len() == 1,
        "the pull for the superseded piece",
    )
    .await;

    let seek = tokio::spawn({
        let buf = buf.clone();
        async move { buf.piece("v", 4).await }
    });
    until_secs(
        || feed.state.lock().cancels.len() == 1,
        "the superseded pull's cancel",
        2,
    )
    .await;
    assert_eq!(feed.drain(1).await, vec![4], "the seek's piece next");
    assert_eq!(
        seek.await.unwrap(),
        Some(Bytes::from(blob(600, 5))),
        "the seek got its piece"
    );
    assert_eq!(
        old.await.unwrap(),
        None,
        "the superseded request ends without its piece (it was never buffered)"
    );

    // The feed now drives from the viewer's newest position.
    assert_eq!(
        feed.drain(1).await,
        vec![5],
        "read-ahead from the newest position"
    );
    assert_eq!(feed.pulls(), vec![1, 4, 5]);
}

#[tokio::test]
async fn failed_pulls_retry_with_backoff_and_reset_on_success() {
    let buf = PieceBuffer::builder().build();
    let feed = FakeFeed::new(&buf, data_map(&[(0, 600, 1), (1, 600, 2), (2, 600, 3)]));
    feed.fail(true);
    buf.attach(feed.as_feed(), plain(3));

    let t = tokio::spawn({
        let buf = buf.clone();
        async move { buf.piece("v", 1).await }
    });
    until_secs(
        || feed.times_of(1).len() >= 4,
        "four failed pulls within the backoff schedule",
        6,
    )
    .await;

    // 0, 250, 750, 1750 ms: not one pull per round trip.
    let times = feed.times_of(1);
    let gap = |a: Instant, b: Instant| (b - a).as_millis() as i64;
    assert!(
        gap(times[0], times[1]) >= 150 && gap(times[0], times[1]) <= 500,
        "first retry ~250 ms"
    );
    assert!(
        gap(times[1], times[2]) >= 400 && gap(times[1], times[2]) <= 800,
        "second retry ~500 ms"
    );
    assert!(
        gap(times[2], times[3]) >= 900 && gap(times[2], times[3]) <= 1400,
        "third retry ~1 s"
    );

    // A success resets the failures; the next failure starts over at 250 ms.
    feed.fail(false);
    until_secs(
        || feed.pulls().len() >= 5,
        "the retry after the backoff",
        10,
    )
    .await;
    feed.fail(true);
    assert_eq!(feed.serve_one(), Some(1), "the retried pull serves piece 1");
    assert_eq!(
        t.await.unwrap(),
        Some(Bytes::from(blob(600, 2))),
        "the viewer got its piece"
    );

    let t2 = tokio::spawn({
        let buf = buf.clone();
        async move { buf.piece("v", 2).await }
    });
    until_secs(
        || feed.times_of(2).len() >= 2,
        "the failed pull of piece 2 to retry",
        3,
    )
    .await;
    let times2 = feed.times_of(2);
    let fresh = gap(times2[0], times2[1]);
    assert!(
        fresh >= 150 && fresh <= 500,
        "failures were reset: the fresh retry is ~250 ms, got {fresh} ms"
    );
    assert_eq!(relay_retry_delay(0), Duration::ZERO);
    assert_eq!(relay_retry_delay(1), Duration::from_millis(250));
    assert_eq!(relay_retry_delay(50), Duration::from_millis(8000));

    buf.dispose();
    feed.fail(false);
    let _ = t2.await;
}

#[tokio::test]
async fn bytes_per_sec_estimate_from_arrived_segments() {
    let buf = PieceBuffer::builder().build();
    let shape = make_list(vec![init_piece(), seg_map(30.0, 0), seg_map(30.0, 0)], 0);
    let feed = FakeFeed::new(&buf, data_map(&[(0, 40, 1), (1, 1200, 2), (2, 1200, 3)]));
    buf.attach(feed.as_feed(), shape);
    buf.opened("v");

    assert_eq!(buf.bytes_per_sec(), None, "nothing arrived yet");
    feed.drain(2).await; // init + the first segment: 30 media seconds
    assert_eq!(
        buf.bytes_per_sec(),
        None,
        "still under a minute of segments"
    );
    feed.drain(1).await; // the second segment: 60 media seconds
    let bps = buf.bytes_per_sec().expect("a minute of segments arrived");
    assert!(
        (bps - 2400.0 / 60.0).abs() < 1e-9,
        "bytes per second from the segments in, got {bps}"
    );
    assert_eq!(feed.pulls(), vec![0, 1, 2]);
}

#[tokio::test]
async fn shape_change_drops_buffer_same_shape_keeps_it() {
    let buf = PieceBuffer::builder().build();
    let shape_a = plain(3);
    let feed = FakeFeed::new(
        &buf,
        data_map(&[(0, 600, 1), (1, 600, 2), (2, 600, 3), (3, 600, 4)]),
    );
    buf.attach(feed.as_feed(), shape_a);
    buf.opened("v");
    feed.drain(3).await;
    assert_eq!(buf.cached_bytes(), 1800);

    // The same shape (count and roles), a new media sequence: the buffer
    // stays, the playlist is written again.
    let shape_a2 = make_list((0..3).map(|_| seg(6.0)).collect(), 7);
    buf.attach(feed.as_feed(), shape_a2);
    assert_eq!(buf.cached_bytes(), 1800, "the same shape keeps the buffer");
    let playlist = buf.playlist().expect("playlist after re-attach");
    assert!(
        playlist.contains("#EXT-X-MEDIA-SEQUENCE:7"),
        "playlist rebuilt from the new shape"
    );

    // A different shape is different content: the buffer starts over.
    let shape_b = plain(4);
    buf.attach(feed.as_feed(), shape_b);
    assert_eq!(buf.cached_bytes(), 0, "the buffer was dropped");
    assert_eq!(buf.bytes_per_sec(), None, "the measurements were dropped");

    // The viewer starts over at the first segment of the new shape.
    buf.opened("v");
    assert_eq!(feed.drain(1).await, vec![0]);
    assert_eq!(buf.cached_bytes(), 600);
}

#[tokio::test]
async fn ready_waits_for_first_attach() {
    let buf = PieceBuffer::builder()
        .wait_limit(Duration::from_millis(250))
        .build();
    let started = Instant::now();
    assert!(!buf.ready().await, "no feed connected yet");
    assert!(
        started.elapsed() >= Duration::from_millis(200),
        "ready waited out the limit"
    );

    let feed = FakeFeed::new(&buf, HashMap::new());
    buf.attach(feed.as_feed(), plain(2));
    let started = Instant::now();
    assert!(buf.ready().await, "ready once attached");
    assert!(
        started.elapsed() < Duration::from_millis(200),
        "ready answers at once after attach"
    );
}

#[tokio::test]
async fn dispose_ends_waiters_and_frees_cache() {
    let buf = PieceBuffer::builder().ahead(1 << 20).back(1 << 20).build();
    let feed = FakeFeed::new(&buf, data_map(&[(0, 600, 1), (1, 600, 2)]));
    buf.attach(feed.as_feed(), plain(2));
    buf.opened("v");
    feed.drain(1).await;
    assert!(buf.cached_bytes() > 0);

    let t = tokio::spawn({
        let buf = buf.clone();
        async move { buf.piece("v", 1).await }
    });
    until(
        || feed.state.lock().pulls.len() == 2,
        "the pull for the waiting viewer",
    )
    .await;

    buf.dispose();
    // Disposing twice, and late feed input, are harmless.
    buf.dispose();
    buf.feed_bytes(u64::MAX, b"junk");
    buf.feed_end(u64::MAX);

    assert_eq!(t.await.unwrap(), None, "the waiting viewer ended with None");
    assert_eq!(buf.cached_bytes(), 0, "the cache was freed");
}

#[tokio::test]
async fn aux_init_request_bounds_and_accounting() {
    let empty = PieceBuffer::builder()
        .wait_limit(Duration::from_millis(100))
        .build();
    assert_eq!(
        empty.playlist(),
        None,
        "no playlist before a feed connected"
    );
    assert!(!empty.live());
    assert_eq!(empty.piece("v", 0).await, None, "no shape: no piece");
    assert!(!empty.ready().await, "ready times out without a feed");

    let buf = PieceBuffer::builder().build();
    let shape = make_list(vec![init_piece(), seg_map(6.0, 0)], 0);
    let feed = FakeFeed::new(&buf, data_map(&[(0, 40, 9), (1, 600, 1)]));
    buf.attach(feed.as_feed(), shape);

    // An init piece request with no segment viewer: pulled through _aux.
    let t = tokio::spawn({
        let buf = buf.clone();
        async move { buf.piece("w", 0).await }
    });
    assert_eq!(
        feed.drain(1).await,
        vec![0],
        "the init piece is pulled for its request"
    );
    assert_eq!(t.await.unwrap(), Some(Bytes::from(blob(40, 9))));
    assert_eq!(
        feed.pulls(),
        vec![0],
        "no read-ahead without a positioned viewer"
    );
    assert_eq!(
        buf.piece("w", 0).await,
        Some(Bytes::from(blob(40, 9))),
        "cached at once"
    );

    assert_eq!(buf.piece("v", 5).await, None, "out of range: None");
    assert_eq!(buf.bytes_from_feed(), 40);
    buf.add_bytes_to_viewers(7); // the route hook for Range-inside-piece answers
    assert_eq!(buf.bytes_to_viewers(), 7);
}
