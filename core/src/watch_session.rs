//! What one viewer actually watched of one opened item, and the rule
//! that turns it into played/peek/partial (`WatchSession` in Dart
//! `packages/core/lib/src/watch_session.dart`, lines 1-133; D3 rule).
//! Pure, so every tracker (device history, Jellyfin) applies the
//! same rule. Sample timestamps are injected epoch milliseconds
//! (Dart feeds a wall `DateTime`; here nothing reads a clock).

/// What a [`WatchSession`] amounts to when it ends (Dart
/// `WatchOutcome`, `watch_session.dart:9-23`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WatchOutcome {
    /// Seen: mark it played and clear the resume point.
    Played,
    /// Already played when opened (or earlier in this session):
    /// stays played whatever happened, with no resume point.
    KeepPlayed,
    /// Barely watched (a peek, a screenshot visit, skipping around):
    /// leave the item as it was.
    Peek,
    /// Part way: resume from `resume_at`.
    Partial,
}

/// The verdict's outcome plus, for [`WatchOutcome::Partial`], where
/// to resume (Dart `WatchVerdict`, `watch_session.dart:25-37`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct WatchVerdict {
    pub outcome: WatchOutcome,
    pub resume_at: Option<f64>,
}

impl WatchVerdict {
    /// It counts as watched (played now, or played before).
    pub fn watched(&self) -> bool {
        matches!(self.outcome, WatchOutcome::Played | WatchOutcome::KeepPlayed)
    }
}

/// One opening of one item on this app (Dart `WatchSession`,
/// `watch_session.dart:51-133`). Fed about once a second via
/// [`WatchSession::sample`] with whether the media plays here and
/// whether this viewer is present (`in`). The basis is `time_in`:
/// wall time the media played while present. Time sat out, joining,
/// gone, paused or held never counts, nor does a jump; two samples
/// further apart than `max_gap` add nothing.
#[derive(Debug, Clone)]
pub struct WatchSession {
    /// Played before this opening; set once known.
    pub played_before: bool,
    /// The resume point before this opening, seconds (0 = none).
    pub resume_before: f64,
    pub max_gap: f64,
    pub started_at_ms: Option<i64>,
    pub ended_at_ms: Option<i64>,
    pub first_position: Option<f64>,
    pub last_position: Option<f64>,
    /// The furthest position seen while present, by playing or jump.
    pub furthest: f64,
    /// Seconds the media played while this viewer was present.
    pub time_in: f64,
    /// The lowest position it played from while present.
    pub played_from: Option<f64>,
    prev: Option<(i64, f64, bool)>, // (at_ms, pos, counting)
}

impl Default for WatchSession {
    fn default() -> Self {
        Self::new()
    }
}

impl WatchSession {
    /// Dart's defaults (`watch_session.dart:61`): `max_gap` 10 s.
    pub fn new() -> Self {
        Self::with_options(false, 0.0, 10.0)
    }

    pub fn with_options(played_before: bool, resume_before: f64, max_gap: f64) -> Self {
        Self {
            played_before,
            resume_before,
            max_gap,
            started_at_ms: None,
            ended_at_ms: None,
            first_position: None,
            last_position: None,
            furthest: 0.0,
            time_in: 0.0,
            played_from: None,
            prev: None,
        }
    }

    /// `time_in` plus the time before the resume point when this
    /// opening continued from it: playing started within 60 s
    /// either way of `resume_before` and nothing before it played
    /// (`watch_session.dart:77-83`).
    pub fn credited(&self) -> f64 {
        let resumed = self.resume_before > 0.0
            && self
                .played_from
                .is_some_and(|from| (from - self.resume_before).abs() <= 60.0);
        self.time_in + if resumed { self.resume_before } else { 0.0 }
    }

    /// One heartbeat sample (`watch_session.dart:87-103`): [at_ms]
    /// is this sample's clock reading. Positions update only while
    /// present; time accrues only between two counting samples
    /// (playing && present at the earlier sample) at most `max_gap`
    /// apart.
    pub fn sample(&mut self, position: f64, playing: bool, present: bool, at_ms: i64) {
        let prev = self.prev;
        self.prev = Some((at_ms, position, playing && present));
        if self.started_at_ms.is_none() {
            self.started_at_ms = Some(at_ms);
        }
        self.ended_at_ms = Some(at_ms);
        if present {
            if self.first_position.is_none() {
                self.first_position = Some(position);
            }
            self.last_position = Some(position);
            self.furthest = self.furthest.max(position);
        }
        let Some((prev_at, prev_pos, prev_counting)) = prev else {
            return;
        };
        if !prev_counting {
            return;
        }
        let dt = (at_ms - prev_at) as f64 / 1_000.0;
        if dt <= 0.0 || dt > self.max_gap {
            return;
        }
        self.time_in += dt;
        self.played_from = Some(match self.played_from {
            None => prev_pos,
            Some(from) => from.min(prev_pos),
        });
    }

    /// The D3 rule (`watch_session.dart:105-132`) for an item
    /// [runtime] seconds long whose ending starts at [ending_start]
    /// (None = the real end): played before stays played; credited
    /// time >= 70 % of runtime, or the ending (the earlier of
    /// [ending_start] and the last 15 %, at most 4 min) reached with
    /// >= 40 %, is played; under max(2 min, 5 %) (at most a quarter
    /// of a short item) is a peek; else partial at the last
    /// position. Unknown runtime (0) never makes it played.
    pub fn verdict(&self, runtime: f64, ending_start: Option<f64>) -> WatchVerdict {
        if self.played_before {
            return WatchVerdict {
                outcome: WatchOutcome::KeepPlayed,
                resume_at: None,
            };
        }
        let t = self.credited();
        if runtime > 0.0 {
            let tail = runtime - 240.0f64.min(0.15 * runtime);
            let end = match ending_start {
                Some(start) if start > 0.0 && start < tail => start,
                _ => tail,
            };
            if t >= 0.7 * runtime || (self.furthest >= end && t >= 0.4 * runtime) {
                return WatchVerdict {
                    outcome: WatchOutcome::Played,
                    resume_at: None,
                };
            }
        }
        let peek_below = if runtime > 0.0 {
            120.0f64.max(0.05 * runtime).min(0.25 * runtime)
        } else {
            120.0
        };
        if t < peek_below {
            return WatchVerdict {
                outcome: WatchOutcome::Peek,
                resume_at: None,
            };
        }
        WatchVerdict {
            outcome: WatchOutcome::Partial,
            resume_at: Some(self.last_position.unwrap_or(0.0)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const T0: i64 = 1_767_225_600_000; // an arbitrary fixed epoch ms

    /// One sample a second for `secs` seconds from wall second `t`,
    /// position moving with the clock from `from` while playing;
    /// returns the wall second after (Dart test helper).
    fn run(
        w: &mut WatchSession,
        t: i64,
        from: f64,
        secs: i64,
        playing: bool,
        present: bool,
    ) -> i64 {
        for i in 0..=secs {
            w.sample(
                from + if playing { i as f64 } else { 0.0 },
                playing,
                present,
                T0 + (t + i) * 1_000,
            );
        }
        t + secs + 1
    }

    fn run_in(w: &mut WatchSession, t: i64, from: f64, secs: i64) -> i64 {
        run(w, t, from, secs, true, true)
    }

    const EP: f64 = 1440.0; // 24 min
    const ED: f64 = 1350.0; // ending starts 1.5 min before the end

    #[test]
    fn counts_played_time_in_pauses_holds_and_jumps_add_nothing() {
        let mut w = WatchSession::new();
        let mut t = run_in(&mut w, 0, 0.0, 60);
        // Held: clock runs, nothing counts.
        t = run(&mut w, t, 60.0, 30, false, true);
        // A jump ahead: only time actually played after it.
        let _ = run_in(&mut w, t, 600.0, 30);
        assert!((w.time_in - 90.0).abs() <= 2.0, "time_in {}", w.time_in);
        assert_eq!(w.furthest, 630.0);
        assert_eq!(w.first_position, Some(0.0));
    }

    #[test]
    fn sat_out_is_not_counted_though_the_media_plays_on() {
        let mut w = WatchSession::new();
        let mut t = run_in(&mut w, 0, 0.0, 120);
        t = run(&mut w, t, 120.0, 1200, true, false);
        let _ = t;
        assert!((w.time_in - 120.0).abs() <= 2.0);
        assert_eq!(w.verdict(EP, None).outcome, WatchOutcome::Partial);
        assert!((w.furthest - 120.0).abs() <= 1.0);
    }

    #[test]
    fn a_stall_longer_than_the_gap_adds_nothing() {
        let mut w = WatchSession::new();
        w.sample(0.0, true, true, T0);
        w.sample(30.0, true, true, T0 + 30_000);
        assert_eq!(w.time_in, 0.0);
    }

    #[test]
    fn drift_corrections_while_watching_do_not_cost_watched_time() {
        let mut w = WatchSession::new();
        let mut pos = 0.0f64;
        for i in 0..=1200i64 {
            if i % 7 == 0 {
                pos += if i % 14 == 0 { 0.5 } else { -0.5 };
            }
            w.sample(pos, true, true, T0 + i * 1_000);
            pos += 1.0;
        }
        assert!((w.time_in - 1200.0).abs() <= 1.0, "time_in {}", w.time_in);
        assert_eq!(w.verdict(EP, None).outcome, WatchOutcome::Played);
    }

    #[test]
    fn played_at_70_percent_or_reaching_the_ending_after_40() {
        let mut full = WatchSession::new();
        run_in(&mut full, 0, 0.0, 1200);
        assert_eq!(full.verdict(EP, Some(ED)).outcome, WatchOutcome::Played);

        let mut skipped = WatchSession::new();
        let t = run_in(&mut skipped, 0, 0.0, 90);
        run_in(&mut skipped, t, 180.0, 1170);
        assert_eq!(skipped.verdict(EP, Some(ED)).outcome, WatchOutcome::Played);
        assert_eq!(skipped.verdict(EP, None).outcome, WatchOutcome::Played);

        let mut half = WatchSession::new();
        let t = run_in(&mut half, 0, 0.0, 800);
        run_in(&mut half, t, ED, 5);
        assert_eq!(half.verdict(EP, Some(ED)).outcome, WatchOutcome::Played);
    }

    #[test]
    fn skipping_around_never_counts_and_a_jump_to_the_end_is_partial() {
        let mut hops = WatchSession::new();
        let mut t = 0;
        let mut p = 0.0;
        while p < EP {
            t = run_in(&mut hops, t, p, 2);
            p += 30.0;
        }
        assert!(hops.furthest > ED);
        assert!(!hops.verdict(EP, Some(ED)).watched());

        let mut jumped = WatchSession::new();
        let t = run_in(&mut jumped, 0, 0.0, 400);
        run_in(&mut jumped, t, EP - 5.0, 5);
        assert_eq!(jumped.verdict(EP, Some(ED)).outcome, WatchOutcome::Partial);
    }

    #[test]
    fn played_before_stays_played_and_a_resume_continues_the_earlier_watch() {
        let mut before = WatchSession::with_options(true, 0.0, 10.0);
        run_in(&mut before, 0, 700.0, 30);
        let v = before.verdict(EP, Some(ED));
        assert_eq!(v.outcome, WatchOutcome::KeepPlayed);
        assert!(v.watched());

        let mut resumed = WatchSession::with_options(false, 600.0, 10.0);
        run_in(&mut resumed, 0, 590.0, 800);
        assert!((resumed.credited() - 1400.0).abs() <= 2.0);
        assert_eq!(resumed.verdict(EP, None).outcome, WatchOutcome::Played);

        // Played from the start again: not double-counted.
        let mut again = WatchSession::with_options(false, 600.0, 10.0);
        run_in(&mut again, 0, 0.0, 300);
        assert!((again.credited() - 300.0).abs() <= 2.0);
    }

    #[test]
    fn peek_leaves_nothing_partial_resumes_at_the_last_position() {
        let mut shot = WatchSession::new();
        run_in(&mut shot, 0, 700.0, 20);
        assert_eq!(shot.verdict(EP, None).outcome, WatchOutcome::Peek);

        let mut peek = WatchSession::with_options(false, 300.0, 10.0);
        run_in(&mut peek, 0, 900.0, 90);
        assert_eq!(peek.verdict(EP, None).outcome, WatchOutcome::Peek);

        let mut movie = WatchSession::new();
        run_in(&mut movie, 0, 0.0, 300);
        assert_eq!(movie.verdict(7200.0, None).outcome, WatchOutcome::Peek);

        let mut part = WatchSession::new();
        let t = run_in(&mut part, 0, 0.0, 500);
        part.sample(450.0, false, true, T0 + t * 1_000);
        let v = part.verdict(EP, None);
        assert_eq!(v.outcome, WatchOutcome::Partial);
        assert_eq!(v.resume_at, Some(450.0));

        let mut clip = WatchSession::new();
        run_in(&mut clip, 0, 0.0, 90);
        assert_eq!(clip.verdict(180.0, None).outcome, WatchOutcome::Partial);
    }

    #[test]
    fn unknown_runtime_never_makes_it_played() {
        let mut w = WatchSession::new();
        run_in(&mut w, 0, 0.0, 1000);
        assert_eq!(w.verdict(0.0, None).outcome, WatchOutcome::Partial);
    }
}
