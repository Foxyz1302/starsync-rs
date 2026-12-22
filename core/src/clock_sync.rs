//! Server-clock offset estimation (`ClockSync` in Dart `clock_sync.dart`).
//!
//! Each ping/pong round trip gives one sample: the client sent at `t0`
//! (the `c` echoed in `pong`), the server stamped `s`, the reply arrived
//! at `t3` (client clock). Assuming the two legs take equally long,
//! `offset = s - (t0 + t3) / 2` with an error of at most `rtt / 2`. The
//! sample with the smallest round trip among the last `window` is used.
//! All clock values are parameters; nothing reads a wall clock.

use std::collections::VecDeque;

#[derive(Debug, Clone)]
struct Sample {
    rtt_ms: i64,
    offset_ms: f64,
}

/// Estimates how far the server's clock is from ours (NTP style).
#[derive(Debug, Clone)]
pub struct ClockSync {
    window: usize,
    samples: VecDeque<Sample>,
}

impl Default for ClockSync {
    fn default() -> Self {
        Self::with_window(16)
    }
}

impl ClockSync {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_window(window: usize) -> Self {
        Self {
            window,
            samples: VecDeque::new(),
        }
    }

    pub fn window(&self) -> usize {
        self.window
    }

    /// Server clock minus local clock, in ms; 0 until the first sample.
    pub fn offset_ms(&self) -> f64 {
        match self.best() {
            Some(sample) => sample.offset_ms,
            None => 0.0,
        }
    }

    /// Round trip of the sample in use, null without samples.
    pub fn rtt_ms(&self) -> Option<i64> {
        self.best().map(|sample| sample.rtt_ms)
    }

    pub fn has_sample(&self) -> bool {
        !self.samples.is_empty()
    }

    /// [sent_ms] and [received_ms] are local epoch ms, [server_ms] the
    /// server's. `sent_ms` is the ping's `c` (the Dart caller passes
    /// `pong.clientMs` here). A negative round trip is ignored.
    pub fn add(&mut self, sent_ms: i64, server_ms: i64, received_ms: i64) {
        let Some(rtt) = received_ms.checked_sub(sent_ms) else { return };
        if rtt < 0 {
            return;
        }
        let offset = server_ms as f64 - (sent_ms as f64 + received_ms as f64) / 2.0;
        self.samples.push_back(Sample {
            rtt_ms: rtt,
            offset_ms: offset,
        });
        while self.samples.len() > self.window {
            self.samples.pop_front();
        }
    }

    pub fn reset(&mut self) {
        self.samples.clear();
    }

    /// The server's clock in epoch ms, given the local clock [local_ms].
    /// The Dart original adds the offset as a `Duration` rounded to
    /// microseconds; here the result is rounded to whole milliseconds.
    pub fn server_now(&self, local_ms: i64) -> i64 {
        let server = i128::from(local_ms) + self.offset_ms().round() as i128;
        server.clamp(i128::from(i64::MIN), i128::from(i64::MAX)) as i64
    }

    fn best(&self) -> Option<&Sample> {
        let mut best: Option<&Sample> = None;
        for sample in &self.samples {
            match best {
                Some(current) if sample.rtt_ms >= current.rtt_ms => {}
                _ => best = Some(sample),
            }
        }
        best
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uses_the_min_rtt_sample_not_the_average() {
        let mut c = ClockSync::new();
        assert_eq!(c.offset_ms(), 0.0);
        assert_eq!(c.rtt_ms(), None);
        assert!(!c.has_sample());
        assert_eq!(c.server_now(1_000), 1_000);
        // Server is 5000 ms ahead. Symmetric 20 ms trip: 6010 - (1000+1020)/2
        // = 6010 - 1010 = 5000 exactly.
        c.add(1000, 6010, 1020);
        // Asymmetric slow trips (300 ms out, 10 back) would skew an average:
        // 7300 - (2000+2310)/2 = 7300 - 2155 = 5145.
        c.add(2000, 7300, 2310);
        // 8400 - (3000+3410)/2 = 8400 - 3205 = 5195.
        c.add(3000, 8400, 3410);
        assert_eq!(c.rtt_ms(), Some(20));
        assert_eq!(c.offset_ms(), 5000.0);
        let local = 1_767_225_600_000_i64;
        assert_eq!(c.server_now(local), local + 5000);
    }

    #[test]
    fn old_samples_age_out_of_the_window() {
        let mut c = ClockSync::with_window(2);
        c.add(0, 105, 10); // offset 105 - 5 = 100, rtt 10
        c.add(0, 250, 100); // offset 250 - 50 = 200, rtt 100
        c.add(0, 250, 100); // offset 200; the first sample ages out
        assert_eq!(c.offset_ms(), 200.0);
    }

    #[test]
    fn extreme_timestamps_never_wrap() {
        let mut c = ClockSync::new();
        c.add(i64::MIN, 0, i64::MAX);
        c.add(i64::MAX, 0, i64::MIN);
        assert!(!c.has_sample());
        c.add(0, 10, 0);
        assert_eq!(c.server_now(i64::MAX), i64::MAX);
        c.reset();
        c.add(0, -10, 0);
        assert_eq!(c.server_now(i64::MIN), i64::MIN);
    }

    #[test]
    fn negative_round_trip_ignored() {
        let mut c = ClockSync::new();
        c.add(10, 0, 5);
        assert!(!c.has_sample());
        assert_eq!(c.rtt_ms(), None);
    }

    #[test]
    fn default_window_is_16_and_reset_clears() {
        let mut c = ClockSync::default();
        assert_eq!(c.window(), 16);
        c.add(0, 10, 0);
        assert!(c.has_sample());
        c.reset();
        assert!(!c.has_sample());
        assert_eq!(c.offset_ms(), 0.0);
    }

    #[test]
    fn half_ms_offset_rounds_to_nearest_ms() {
        let mut c = ClockSync::new();
        // offset = 100 - (0+1)/2 = 99.5; server_now returns whole ms.
        c.add(0, 100, 1);
        assert_eq!(c.offset_ms(), 99.5);
        assert_eq!(c.server_now(0), 100);
    }
}
