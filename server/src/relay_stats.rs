// Vendored from the MIT-licensed rustysync Starsync port (poland4000); see NOTICE.md.
// Upstream: crates/starsync-server/src/relay_stats.rs
//! How fast bytes move through the server, coarse enough for `state`
//! (sent every second): the relay source's delivery rate and each
//! member's read rate.
//!
//! Port of `packages/server/lib/src/relay_stats.dart`.

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use parking_lot::Mutex;

/// `bytes_per_sec` kept to two significant digits (under 10 kB/s: 0), so
/// the state does not change with every byte.
pub fn round_rate(bytes_per_sec: f64) -> i64 {
    if !bytes_per_sec.is_finite() || bytes_per_sec < 10_000.0 {
        return 0;
    }
    let mut unit: i64 = 1;
    while bytes_per_sec / (unit as f64) >= 100.0 {
        match unit.checked_mul(10) {
            Some(next) => unit = next,
            None => break,
        }
    }
    ((bytes_per_sec / (unit as f64)).round() as i64).saturating_mul(unit)
}

/// Time a relay's feed had at least one pull in flight. The tracks of a
/// media share one (they share the source's uplink), so its time counts
/// once however many tracks pull at the same moment.
///
/// The clock is a cheap clonable handle, so tracks can share one instance
/// as they do in Dart (`FeedClock clock`).
#[derive(Debug, Clone, Default)]
pub struct FeedClock {
    inner: Arc<Mutex<FeedClockState>>,
}

#[derive(Debug, Default)]
struct FeedClockState {
    open: u32,
    elapsed: Duration,
    since: Option<Instant>,
}

impl FeedClock {
    pub fn new() -> Self {
        Self::default()
    }

    /// A pull started (on one of the tracks sharing the clock).
    pub fn start(&self) {
        let mut st = self.inner.lock();
        if st.open == 0 {
            st.since = Some(Instant::now());
        }
        st.open = st.open.saturating_add(1);
    }

    /// A pull finished. Stops timing once no pull is in flight.
    pub fn stop(&self) {
        let mut st = self.inner.lock();
        if st.open == 0 {
            return;
        }
        st.open -= 1;
        if st.open == 0 {
            if let Some(since) = st.since.take() {
                st.elapsed += since.elapsed();
            }
        }
    }

    /// Total time at least one pull was in flight.
    pub fn busy(&self) -> Duration {
        let st = self.inner.lock();
        let running = match st.since {
            Some(since) => since.elapsed(),
            None => Duration::ZERO,
        };
        st.elapsed + running
    }
}

/// The source's delivery rate: bytes over the time a pull was in flight,
/// so a buffer that is full (the source idles) does not read as a slow
/// source. Smoothed over about [window] of busy time; null until
/// [settle] of busy time has been measured.
#[derive(Debug, Clone)]
pub struct SourceRate {
    pub window: Duration,
    pub settle: Duration,
    bytes: u64,
    busy: Duration,
    measured: Duration,
    rate_now: Option<f64>,
}

impl Default for SourceRate {
    fn default() -> Self {
        Self::new()
    }
}

impl SourceRate {
    pub const DEFAULT_WINDOW: Duration = Duration::from_secs(4);
    pub const DEFAULT_SETTLE: Duration = Duration::from_secs(2);

    pub fn new() -> Self {
        Self::with_window(Self::DEFAULT_WINDOW, Self::DEFAULT_SETTLE)
    }

    pub fn with_window(window: Duration, settle: Duration) -> Self {
        Self {
            window,
            settle,
            bytes: 0,
            busy: Duration::ZERO,
            measured: Duration::ZERO,
            rate_now: None,
        }
    }

    /// Takes the feed's totals now: all bytes so far, all busy time so far.
    /// Gaps under a quarter second of busy time wait for the next sample
    /// (a pull's first-byte wait would dominate them).
    pub fn sample(&mut self, bytes: u64, busy: Duration) {
        if bytes < self.bytes || busy < self.busy {
            // Totals went back (a new feed): start over.
            self.bytes = bytes;
            self.busy = busy;
            return;
        }
        let db = bytes - self.bytes;
        let dt = busy - self.busy;
        if dt < Duration::from_millis(250) {
            return;
        }
        self.bytes = bytes;
        self.busy = busy;
        let secs = dt.as_micros() as f64 / 1_000_000.0;
        let now = db as f64 / secs;
        let window_secs = self.window.as_micros() as f64 / 1_000_000.0;
        let w = if window_secs <= 0.0 {
            1.0
        } else {
            (secs / window_secs).clamp(0.0, 1.0)
        };
        self.rate_now = Some(match self.rate_now {
            None => now,
            Some(previous) => previous + (now - previous) * w,
        });
        self.measured += dt;
    }

    /// Bytes per second, rounded ([round_rate]); 0 while not settled.
    pub fn rate(&self) -> i64 {
        if self.measured < self.settle {
            return 0;
        }
        match self.rate_now {
            Some(rate) => round_rate(rate),
            None => 0,
        }
    }
}

/// Each member's read rate from the server: the change of its
/// `bytesServed` over the last [window].
#[derive(Debug, Clone)]
pub struct ReadRates {
    pub window: Duration,
    seen: HashMap<String, VecDeque<(DateTime<Utc>, i64)>>,
}

impl Default for ReadRates {
    fn default() -> Self {
        Self::new()
    }
}

impl ReadRates {
    pub const DEFAULT_WINDOW: Duration = Duration::from_secs(5);

    pub fn new() -> Self {
        Self::with_window(Self::DEFAULT_WINDOW)
    }

    pub fn with_window(window: Duration) -> Self {
        Self {
            window,
            seen: HashMap::new(),
        }
    }

    /// Records `served` totals by token at `now`; returns each token's rate
    /// (rounded). Tokens not in `served` are forgotten.
    pub fn sample(
        &mut self,
        now: DateTime<Utc>,
        served: &HashMap<String, i64>,
    ) -> HashMap<String, i64> {
        self.retain_tokens(|token| served.contains_key(token));
        served.iter().map(|(token, &value)| {
            (token.clone(), self.sample_one(now, token, value))
        }).collect()
    }

    pub(crate) fn retain_tokens(&mut self, keep: impl Fn(&str) -> bool) {
        self.seen.retain(|token, _| keep(token));
    }

    /// Sample without building a second map or cloning a known token.
    pub(crate) fn sample_one(&mut self, now: DateTime<Utc>, token: &str, value: i64) -> i64 {
        let list = match self.seen.get_mut(token) {
            Some(list) => list,
            None => self.seen.entry(token.to_owned()).or_default(),
        };
        list.push_back((now, value));
        while list.len() > 1 {
            let reached = now.signed_duration_since(list[1].0).to_std()
                .is_ok_and(|elapsed| elapsed >= self.window);
            if !reached {
                break;
            }
            list.pop_front();
        }
        let (first_time, first_value) = list[0];
        let secs = now.signed_duration_since(first_time).num_microseconds()
            .unwrap_or(0) as f64 / 1_000_000.0;
        if secs <= 0.0 {
            0
        } else {
            round_rate(value.saturating_sub(first_value) as f64 / secs)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    #[test]
    fn rates_keep_two_significant_digits_and_zero_under_ten_kb_per_sec() {
        assert_eq!(round_rate(3_249_999.0), 3_200_000);
        assert_eq!(round_rate(87_654.0), 88_000);
        assert_eq!(round_rate(9_999.0), 0);
        assert_eq!(round_rate(f64::NAN), 0);
        assert_eq!(round_rate(f64::INFINITY), 0);
        assert_eq!(round_rate(-1_000_000.0), 0);
        assert_eq!(round_rate(10_000.0), 10_000);
    }

    #[test]
    fn source_rate_counts_busy_time_only_and_settles_first() {
        let mut r = SourceRate::new();
        r.sample(2_000_000, Duration::from_secs(1));
        assert_eq!(r.rate(), 0, "under 2 s of busy time");
        r.sample(4_000_000, Duration::from_secs(2));
        assert_eq!(r.rate(), 2_000_000);
        // The buffer is full: no pull, no bytes, no busy time: the rate holds.
        r.sample(4_000_000, Duration::from_secs(2));
        assert_eq!(r.rate(), 2_000_000);
        // Slower now (0.5 MB/s): moves toward it over the window.
        r.sample(5_000_000, Duration::from_secs(4));
        let slowed = r.rate();
        assert!(slowed > 500_000 && slowed < 2_000_000, "{slowed}");
        // A new feed (totals back to 0) starts over without a bogus sample.
        let before = r.rate();
        r.sample(0, Duration::ZERO);
        assert_eq!(r.rate(), before);
    }

    #[test]
    fn read_rates_are_bytes_served_over_the_last_five_seconds_and_forget_tokens() {
        let mut rates = ReadRates::new();
        let t0 = Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap();
        let served = |a: i64, b: i64| HashMap::from([("a".to_string(), a), ("b".to_string(), b)]);
        assert_eq!(
            rates.sample(t0, &served(0, 0)),
            HashMap::from([("a".to_string(), 0), ("b".to_string(), 0)])
        );
        for i in 1..=10 {
            let out = rates.sample(t0 + chrono::Duration::seconds(i), &served(i * 2_000_000, 0));
            assert_eq!(out.get("a"), Some(&2_000_000));
            assert_eq!(out.get("b"), Some(&0));
        }
        // a stops reading: its rate falls to 0 once the window has passed.
        let only_a = HashMap::from([("a".to_string(), 20_000_000)]);
        let mut out = HashMap::new();
        for i in 11..=16 {
            out = rates.sample(t0 + chrono::Duration::seconds(i), &only_a);
        }
        assert_eq!(out, HashMap::from([("a".to_string(), 0)]));
    }

    #[test]
    fn sampling_one_token_keeps_storage_and_discards_departed_history() {
        let mut rates = ReadRates::new();
        let now = Utc::now();
        assert_eq!(rates.sample_one(now, "a", 0), 0);
        let token = rates.seen.keys().next().unwrap().as_ptr();
        for i in 1..=30 {
            let at = now + chrono::Duration::seconds(i);
            assert_eq!(rates.sample_one(at, "a", i * 100_000), 100_000);
        }
        assert_eq!(rates.seen.keys().next().unwrap().as_ptr(), token);
        assert_eq!(rates.seen["a"].len(), 6);
        rates.retain_tokens(|_| false);
        assert_eq!(rates.sample_one(now + chrono::Duration::seconds(31), "a", 0), 0);
    }

    #[test]
    fn feed_clock_counts_nested_pulls_once() {
        let clock = FeedClock::new();
        assert_eq!(clock.busy(), Duration::ZERO);
        clock.start();
        clock.start();
        std::thread::sleep(Duration::from_millis(5));
        clock.stop();
        assert!(clock.busy() > Duration::ZERO, "still one pull in flight");
        clock.stop();
        let stopped = clock.busy();
        std::thread::sleep(Duration::from_millis(5));
        assert_eq!(clock.busy(), stopped, "no pull in flight: stopped");
        clock.stop(); // extra stop is harmless
        assert_eq!(clock.busy(), stopped);
    }
}
