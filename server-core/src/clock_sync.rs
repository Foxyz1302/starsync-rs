// Vendored from the MIT-licensed rustysync Starsync port (poland4000); see NOTICE.md.
// Upstream: crates/starsync-core/src/clock_sync.rs
//! Port target: `packages/core/lib/src/clock_sync.dart` (see PORT_STATUS.md).
//!
//! Estimates how far the server's clock is from ours (NTP style).
//!
//! Each ping/pong round trip gives one sample: the client sent at `sent_ms`,
//! the server stamped `server_ms`, the reply arrived at `received_ms` (all on
//! the local clock, epoch ms). Assuming the two legs take equally long,
//! `offset = server_ms - (sent_ms + received_ms) / 2` with an error of at
//! most `rtt / 2`. The sample with the smallest round trip among the last
//! [`DEFAULT_WINDOW`] is the most trustworthy, so that one is used; on a tie
//! the earliest added sample wins (Dart keeps the first strict minimum).
//!
//! Differences from Dart, all deliberate:
//! - Time is epoch milliseconds ([`i64`]) instead of `DateTime`; use
//!   `ClockSync::offset_ms` for the full-precision offset (Dart rounds
//!   `serverNow` to whole microseconds, [`ClockSync::server_now_at`] to
//!   whole ms).
//! - Round-trip subtraction is overflow-checked (Dart ints are
//!   arbitrary-precision); an overflowing subtraction is ignored like a
//!   negative round trip.
//! - The local clock is an injectable [`LocalClock`] so tests (and the
//!   desktop client's `clock:` parameter) are deterministic.

use std::fmt;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

/// Number of samples kept for the min-RTT selection (Dart default 16).
pub const DEFAULT_WINDOW: usize = 16;

/// Deterministic, injectable local clock: epoch milliseconds.
///
/// The real client passes the wall clock; tests pass a closure returning a
/// fixed value (or a scripted sequence) so every conversion is exact.
pub type LocalClock = Arc<dyn Fn() -> i64 + Send + Sync>;

/// The system wall clock as epoch ms; the default [`LocalClock`].
#[must_use]
pub fn system_clock() -> LocalClock {
    Arc::new(|| {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0)
    })
}

/// One ping/pong round trip: its round-trip time and the NTP-style offset
/// `server_ms - (sent_ms + received_ms) / 2` (server clock minus local clock).
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct Sample {
    /// Round trip of this sample in ms (`received_ms - sent_ms`).
    pub rtt_ms: i64,
    /// Server clock minus local clock, in ms.
    pub offset_ms: f64,
}

/// Estimates how far the server's clock is from ours (NTP style).
///
/// See the module docs for the model; ARCHITECTURE.md "Sync model",
/// "Clock offset" for how it is used.
#[derive(Clone)]
pub struct ClockSync {
    window: usize,
    samples: Vec<Sample>,
    local_clock: LocalClock,
}

impl fmt::Debug for ClockSync {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ClockSync")
            .field("window", &self.window)
            .field("samples", &self.samples)
            .finish_non_exhaustive()
    }
}

impl Default for ClockSync {
    fn default() -> Self {
        Self::new()
    }
}

impl ClockSync {
    /// A syncer with the default [`DEFAULT_WINDOW`] window and the system
    /// clock.
    #[must_use]
    pub fn new() -> Self {
        Self::with_window_and_clock(DEFAULT_WINDOW, system_clock())
    }

    /// A syncer keeping at most `window` samples (Dart `window:`).
    #[must_use]
    pub fn with_window(window: usize) -> Self {
        Self::with_window_and_clock(window, system_clock())
    }

    /// A syncer with the default window and a deterministic, injectable
    /// local clock (Dart's desktop `SyncClient(clock: ...)`).
    #[must_use]
    pub fn with_clock(local_clock: LocalClock) -> Self {
        Self::with_window_and_clock(DEFAULT_WINDOW, local_clock)
    }

    /// A syncer with both a custom window and a custom local clock.
    #[must_use]
    pub fn with_window_and_clock(window: usize, local_clock: LocalClock) -> Self {
        Self {
            window,
            samples: Vec::new(),
            local_clock,
        }
    }

    /// The configured window (how many samples are kept).
    #[must_use]
    pub fn window(&self) -> usize {
        self.window
    }

    /// The samples currently kept, oldest first.
    #[must_use]
    pub fn samples(&self) -> &[Sample] {
        &self.samples
    }

    /// Server clock minus local clock, in ms; 0 until the first sample.
    ///
    /// The offset of the smallest-round-trip sample among the kept ones;
    /// on a tie the earliest added sample wins.
    #[must_use]
    pub fn offset_ms(&self) -> f64 {
        // Iterator::min_by_key returns the first minimum, matching the
        // Dart loop's strict `<`.
        self.samples
            .iter()
            .min_by_key(|s| s.rtt_ms)
            .map_or(0.0, |s| s.offset_ms)
    }

    /// Round trip of the sample in use, [`None`] without samples.
    #[must_use]
    pub fn rtt_ms(&self) -> Option<i64> {
        self.samples.iter().map(|s| s.rtt_ms).min()
    }

    /// Whether at least one sample has been kept.
    #[must_use]
    pub fn has_sample(&self) -> bool {
        !self.samples.is_empty()
    }

    /// Adds one ping/pong sample; `sent_ms` and `received_ms` are local
    /// epoch ms, `server_ms` the server's stamp of the ping.
    ///
    /// A negative round trip is ignored (the reply cannot precede the
    /// ping), and so is an overflowing one (Dart's ints are
    /// arbitrary-precision; here the arithmetic is checked and an overflow
    /// is treated as invalid rather than allowed to panic or wrap).
    pub fn add(&mut self, sent_ms: i64, server_ms: i64, received_ms: i64) {
        let Some(rtt) = received_ms.checked_sub(sent_ms) else {
            return;
        };
        if rtt < 0 {
            return;
        }
        let offset_ms = server_ms as f64 - (sent_ms as f64 + received_ms as f64) / 2.0;
        self.samples.push(Sample {
            rtt_ms: rtt,
            offset_ms,
        });
        if self.samples.len() > self.window {
            self.samples.remove(0);
        }
    }

    /// Forgets all samples (`offset_ms` is 0 until the next pong).
    pub fn reset(&mut self) {
        self.samples.clear();
    }

    /// The local clock's current reading, from the injected [`LocalClock`].
    #[must_use]
    pub fn now_ms(&self) -> i64 {
        (self.local_clock)()
    }

    /// The server's clock now, given the local clock `local_ms`
    /// (Dart `serverNow(DateTime local)`): the local reading plus the
    /// offset, rounded half away from zero to whole ms.
    #[must_use]
    pub fn server_now_at(&self, local_ms: i64) -> i64 {
        (local_ms as f64 + self.offset_ms()).round() as i64
    }

    /// The server's clock now, on the injected local clock.
    #[must_use]
    pub fn server_now_ms(&self) -> i64 {
        self.server_now_at(self.now_ms())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_sync_reads_zero_offset_and_no_rtt() {
        let c = ClockSync::new();
        assert_eq!(c.offset_ms(), 0.0);
        assert_eq!(c.rtt_ms(), None);
        assert!(!c.has_sample());
        assert!(c.samples().is_empty());
        assert_eq!(c.window(), DEFAULT_WINDOW);
        // Without samples serverNow is the local clock unchanged.
        assert_eq!(c.server_now_at(1_757_900_000_123), 1_757_900_000_123);
    }

    #[test]
    fn uses_the_min_rtt_sample_not_the_average() {
        // Port of packages/core/test/core_test.dart "uses the min-RTT
        // sample, not the average".
        let mut c = ClockSync::new();
        // Server is 5000 ms ahead. Symmetric 10 ms trip: exact.
        c.add(1000, 6010, 1020);
        // Asymmetric slow trips (300 ms out, 10 back) would skew an average.
        c.add(2000, 7300, 2310);
        c.add(3000, 8400, 3410);
        assert_eq!(c.rtt_ms(), Some(20));
        assert_eq!(c.offset_ms(), 5000.0);
        let local = 1_767_225_600_000; // 2026-01-01 UTC in epoch ms
        assert_eq!(c.server_now_at(local), local + 5000);
        assert!(c.has_sample());
    }

    #[test]
    fn old_samples_age_out_of_the_window() {
        // Port of core_test.dart "old samples age out of the window".
        let mut c = ClockSync::with_window(2);
        c.add(0, 105, 10); // offset 100
        c.add(0, 250, 100); // offset 200
        c.add(0, 250, 100); // offset 200; the offset-100 sample drops out
        assert_eq!(c.offset_ms(), 200.0);
        assert_eq!(c.samples().len(), 2);
        assert_eq!(c.samples()[0].offset_ms, 200.0);
        assert_eq!(c.samples()[1].offset_ms, 200.0);
    }

    #[test]
    fn negative_round_trip_ignored() {
        // Port of core_test.dart "negative round trip ignored".
        let mut c = ClockSync::new();
        c.add(10, 0, 5);
        assert!(!c.has_sample());
        assert_eq!(c.offset_ms(), 0.0);
        assert_eq!(c.rtt_ms(), None);
    }

    #[test]
    fn zero_round_trip_is_kept_and_wins_the_selection() {
        let mut c = ClockSync::new();
        c.add(42, 100, 42); // rtt 0, offset 58
        c.add(0, 200, 100); // rtt 100, offset 150
        assert_eq!(c.rtt_ms(), Some(0));
        assert_eq!(c.offset_ms(), 58.0);
    }

    #[test]
    fn an_equal_rtt_keeps_the_first_sample() {
        let mut c = ClockSync::new();
        c.add(0, 110, 20); // rtt 20, offset 100
        c.add(100, 320, 120); // rtt 20, offset 210
        assert_eq!(c.samples().len(), 2);
        assert_eq!(c.rtt_ms(), Some(20));
        assert_eq!(c.offset_ms(), 100.0);
    }

    #[test]
    fn out_of_order_samples_are_scored_individually() {
        // Samples need not arrive in increasing order; each is scored on
        // its own times, and the min-RTT one wins wherever it sits.
        let mut c = ClockSync::new();
        c.add(1_000_000, 1_000_100, 1_000_050); // rtt 50, offset 75
        c.add(500, 530, 510); // rtt 10, offset 25
        c.add(2_000_000, 2_000_050, 2_000_080); // rtt 80, offset 10
        assert_eq!(c.rtt_ms(), Some(10));
        assert_eq!(c.offset_ms(), 25.0);
    }

    #[test]
    fn a_better_sample_replaces_the_one_in_use() {
        let mut c = ClockSync::new();
        c.add(0, 100, 100); // rtt 100, offset 50
        assert_eq!(c.offset_ms(), 50.0);
        c.add(0, 20, 20); // rtt 20, offset 10
        assert_eq!(c.rtt_ms(), Some(20));
        assert_eq!(c.offset_ms(), 10.0);
    }

    #[test]
    fn negative_offsets_and_half_ms_rounding() {
        let mut c = ClockSync::new();
        c.add(1000, 945, 1010); // rtt 10, offset -60
        assert_eq!(c.offset_ms(), -60.0);
        assert_eq!(c.server_now_at(1000), 940);

        // Dart rounds the offset half away from zero (Duration µs, .round()).
        let mut ahead = ClockSync::new();
        ahead.add(0, 5, 9); // rtt 9, offset 0.5
        assert_eq!(ahead.offset_ms(), 0.5);
        assert_eq!(ahead.server_now_at(0), 1);

        let mut behind = ClockSync::new();
        behind.add(0, 4, 9); // rtt 9, offset -0.5
        assert_eq!(behind.offset_ms(), -0.5);
        assert_eq!(behind.server_now_at(0), -1);
    }

    #[test]
    fn large_offsets_round_trip_through_f64_exactly() {
        let mut c = ClockSync::new();
        // A server a year off: 1e12 ms is far below f64's 2^53 exact range.
        c.add(0, 1_000_000_000_000, 100); // rtt 100, offset 999_999_999_950
        assert_eq!(c.rtt_ms(), Some(100));
        assert_eq!(c.offset_ms(), 999_999_999_950.0);
        assert_eq!(c.server_now_at(1000), 1_000_000_000_950);
    }

    #[test]
    fn a_window_of_one_keeps_only_the_latest_sample() {
        let mut c = ClockSync::with_window(1);
        c.add(0, 100, 10); // rtt 10, offset 95
        c.add(0, 200, 20); // rtt 20, offset 190
        assert_eq!(c.samples().len(), 1);
        assert_eq!(c.samples()[0].offset_ms, 190.0);
        assert_eq!(c.offset_ms(), 190.0);
        assert_eq!(c.rtt_ms(), Some(20));
    }

    #[test]
    fn a_window_of_zero_never_keeps_a_sample() {
        // Dart does the same: push then remove the oldest.
        let mut c = ClockSync::with_window(0);
        c.add(0, 100, 10);
        assert!(!c.has_sample());
        assert_eq!(c.offset_ms(), 0.0);
    }

    #[test]
    fn reset_clears_and_starts_over() {
        let mut c = ClockSync::new();
        c.add(1000, 6010, 1020);
        assert!(c.has_sample());
        c.reset();
        assert!(!c.has_sample());
        assert_eq!(c.offset_ms(), 0.0);
        assert_eq!(c.rtt_ms(), None);
        c.add(0, 30, 10); // rtt 10, offset 25
        assert_eq!(c.offset_ms(), 25.0);
    }

    #[test]
    fn extreme_times_do_not_panic_or_create_samples() {
        let mut c = ClockSync::new();
        c.add(i64::MAX, 0, i64::MIN); // would overflow; ignored like Dart's
        // negative round trip, without wrapping into a fake positive one.
        assert!(!c.has_sample());
    }

    #[test]
    fn injectable_clock_makes_conversions_deterministic() {
        let mut c = ClockSync::with_clock(Arc::new(|| 1_000));
        c.add(990, 1030, 1000); // rtt 10, offset 35
        assert_eq!(c.now_ms(), 1_000);
        assert_eq!(c.server_now_ms(), 1_035);
        assert_eq!(c.server_now_at(5_000), 5_035);
    }

    #[test]
    fn sample_serializes_for_diagnostics() {
        let s = Sample {
            rtt_ms: 20,
            offset_ms: 5000.0,
        };
        let json = serde_json::to_string(&s).expect("serialize");
        assert_eq!(json, r#"{"rtt_ms":20,"offset_ms":5000.0}"#);
        let back: Sample = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(back, s);
    }
}
