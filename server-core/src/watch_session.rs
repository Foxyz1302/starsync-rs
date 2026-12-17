// Vendored from the MIT-licensed rustysync Starsync port (poland4000); see NOTICE.md.
// Upstream: crates/starsync-core/src/watch_session.rs
//! Port of `packages/core/lib/src/watch_session.dart`.
//!
//! What one viewer actually watched of one opened item, and the rule that
//! turns it into "watched", "barely looked" or "stopped part way" (D3).
//! Pure, so every tracker (the device history, Jellyfin, AniList later)
//! applies the same rule. See ARCHITECTURE.md "Watch tracking".
//!
//! The wall clock is `chrono::DateTime<Utc>`; every test drives it with
//! fixed seconds, so samples and verdicts stay deterministic.

use std::fmt;

use chrono::{DateTime, Utc};

/// What a [`WatchSession`] amounts to when it ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum WatchOutcome {
    /// Seen: mark it played and clear the resume point.
    Played,
    /// Already played when opened (or earlier in this session): stays played
    /// whatever happened, with no resume point.
    KeepPlayed,
    /// Barely watched (a peek, a screenshot visit, skipping around): leave
    /// the item as it was.
    Peek,
    /// Part way: resume from [`WatchVerdict::resume_at`].
    Partial,
}

impl fmt::Display for WatchOutcome {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let name = match self {
            WatchOutcome::Played => "played",
            WatchOutcome::KeepPlayed => "keepPlayed",
            WatchOutcome::Peek => "peek",
            WatchOutcome::Partial => "partial",
        };
        f.write_str(name)
    }
}

/// The verdict of one opening: an outcome and, for [`WatchOutcome::Partial`],
/// where to resume.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct WatchVerdict {
    /// How this opening amounts to the item.
    pub outcome: WatchOutcome,
    /// Where to resume, seconds ([`WatchOutcome::Partial`] only).
    pub resume_at: Option<f64>,
}

impl WatchVerdict {
    /// It counts as watched (played now, or played before).
    pub fn watched(&self) -> bool {
        matches!(
            self.outcome,
            WatchOutcome::Played | WatchOutcome::KeepPlayed
        )
    }
}

impl fmt::Display for WatchVerdict {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.resume_at {
            Some(at) => write!(f, "WatchVerdict({}, {})", self.outcome, dart_double(at)),
            None => write!(f, "WatchVerdict({})", self.outcome),
        }
    }
}

/// Formats like Dart's `double.toString` (`450` -> `"450.0"`).
fn dart_double(value: f64) -> String {
    if value.is_finite() && value.fract() == 0.0 {
        format!("{value:.1}")
    } else {
        format!("{value}")
    }
}

/// One sample the session is fed: the player's position, whether the media
/// plays here and whether the viewer is In.
#[derive(Debug, Clone, Copy)]
struct Sample {
    at: DateTime<Utc>,
    pos: f64,
    counting: bool,
}

/// One opening of one item on this app. Fed about once a second
/// ([`sample`](Self::sample)) with the player's position, whether the media
/// plays here (the server's transport is playing and this player plays it)
/// and whether this viewer is In (present: `in`, from the presence the
/// server reports for it).
///
/// The basis is `time_in`: wall time the media played while this viewer was
/// In. Time sat out (Away), joining, gone, paused or held never counts, nor
/// does a jump: skipping around adds only the time actually played. Two
/// samples further apart than `max_gap` add nothing (the app stalled). A
/// resume carries the earlier watch: when what played here starts at about
/// the resume point (`resume_before`, 60 s either way) and nothing before it
/// played, the time up to it counts as watched before
/// ([`credited`](Self::credited)).
#[derive(Debug, Clone)]
pub struct WatchSession {
    /// Played before this opening (Jellyfin `UserData.Played`, the device's
    /// watch history); set once known (Jellyfin answers after the open).
    pub played_before: bool,
    /// The resume point before this opening, seconds (0 = none).
    pub resume_before: f64,
    /// The largest gap, seconds, between two samples that still counts as
    /// continuous play (Dart default: 10).
    pub max_gap: f64,

    pub started_at: Option<DateTime<Utc>>,
    pub ended_at: Option<DateTime<Utc>>,
    pub first_position: Option<f64>,
    pub last_position: Option<f64>,
    /// The furthest position seen while In, reached by playing or by a jump.
    pub furthest: f64,
    /// Seconds the media played while this viewer was In.
    pub time_in: f64,
    /// The lowest position it played from while In; None before any.
    pub played_from: Option<f64>,

    prev: Option<Sample>,
}

impl Default for WatchSession {
    fn default() -> Self {
        Self {
            played_before: false,
            resume_before: 0.0,
            max_gap: 10.0,
            started_at: None,
            ended_at: None,
            first_position: None,
            last_position: None,
            furthest: 0.0,
            time_in: 0.0,
            played_from: None,
            prev: None,
        }
    }
}

impl WatchSession {
    /// A fresh opening with the Dart defaults: not played before, no resume
    /// point, a 10 s gap tolerance.
    pub fn new() -> Self {
        Self::default()
    }

    /// Sets `played_before` (builder style, like the Dart named argument).
    pub fn played_before(mut self, played: bool) -> Self {
        self.played_before = played;
        self
    }

    /// Sets the resume point before this opening, seconds (builder style).
    pub fn resume_before(mut self, seconds: f64) -> Self {
        self.resume_before = seconds;
        self
    }

    /// Sets the sample gap tolerance, seconds (builder style).
    pub fn max_gap(mut self, seconds: f64) -> Self {
        self.max_gap = seconds;
        self
    }

    /// Feeds one sample: the player's `position`, whether the media `plays`
    /// here and whether this viewer is `present` (`in`), at wall time `at`.
    ///
    /// The interval from the previous sample to this one counts only when
    /// the previous sample was itself playing and present, the two samples
    /// are at most `max_gap` apart, and `at` moved forward.
    pub fn sample(&mut self, position: f64, playing: bool, present: bool, at: DateTime<Utc>) {
        let prev = self.prev.replace(Sample {
            at,
            pos: position,
            counting: playing && present,
        });
        if self.started_at.is_none() {
            self.started_at = Some(at);
        }
        self.ended_at = Some(at);
        if present {
            if self.first_position.is_none() {
                self.first_position = Some(position);
            }
            self.last_position = Some(position);
            self.furthest = self.furthest.max(position);
        }
        let Some(prev) = prev else { return };
        if !prev.counting {
            return;
        }
        let dt = (at - prev.at).num_milliseconds() as f64 / 1000.0;
        if dt <= 0.0 || dt > self.max_gap {
            return;
        }
        self.time_in += dt;
        self.played_from = Some(match self.played_from {
            None => prev.pos,
            Some(from) => from.min(prev.pos),
        });
    }

    /// `time_in` plus the time before the resume point when this opening
    /// continued from it.
    pub fn credited(&self) -> f64 {
        let resumed = self.resume_before > 0.0
            && self
                .played_from
                .is_some_and(|from| (from - self.resume_before).abs() <= 60.0);
        self.time_in + if resumed { self.resume_before } else { 0.0 }
    }

    /// The rule, for an item `runtime` seconds long whose ending starts at
    /// `ending_start` (an Outro segment or ED chapter; None = the real end):
    ///
    /// - played before: [`WatchOutcome::KeepPlayed`];
    /// - [`credited()`](Self::credited) time In >= 70 % of the runtime, or
    ///   the ending was reached ([`furthest`](Self::furthest)) with it
    ///   >= 40 %: [`WatchOutcome::Played`]. The ending is the earlier of
    ///   `ending_start` and the last 15 % (at most 4 min): someone who
    ///   watched that far and stops is done with it. Any watch Jellyfin's
    ///   own rule counts (a position past 90 %, reached by playing) counts
    ///   here too, also with the opening and ending skipped;
    /// - credited under max(2 min, 5 %) (at most a quarter of a short item):
    ///   [`WatchOutcome::Peek`];
    /// - else [`WatchOutcome::Partial`] at the last position.
    ///
    /// An unknown runtime (0) never makes it played.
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
                Some(ending) if ending > 0.0 && ending < tail => ending,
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
    use chrono::TimeZone;

    const EP: f64 = 1440.0; // 24 min
    const ED: f64 = 1350.0; // the ending starts 1.5 min before the end

    fn t0() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap()
    }

    fn at(second: i64) -> DateTime<Utc> {
        t0() + chrono::Duration::seconds(second)
    }

    fn assert_close(actual: f64, expected: f64, tol: f64) {
        assert!(
            (actual - expected).abs() <= tol,
            "expected {expected} +/- {tol}, got {actual}"
        );
    }

    /// One sample a second for `secs` seconds from wall second `t`, the
    /// position moving with the wall clock from `from` while playing;
    /// returns the wall second after.
    fn run(
        w: &mut WatchSession,
        t: i64,
        from: f64,
        secs: i64,
        playing: bool,
        present: bool,
    ) -> i64 {
        for i in 0..=secs {
            let position = if playing { from + i as f64 } else { from };
            w.sample(position, playing, present, at(t + i));
        }
        t + secs + 1
    }

    #[test]
    fn counts_the_time_it_played_while_in_pauses_holds_and_jumps_add_nothing() {
        let mut w = WatchSession::new();
        let mut t = run(&mut w, 0, 0.0, 60, true, true);
        // Held (the server waits for someone): the clock runs, nothing counts.
        t = run(&mut w, t, 60.0, 30, false, true);
        // A jump ahead: only the time actually played after it.
        let _ = run(&mut w, t, 600.0, 30, true, true);
        assert_close(w.time_in, 90.0, 2.0);
        assert_close(w.furthest, 630.0, 0.0);
        assert_eq!(w.first_position, Some(0.0));
    }

    #[test]
    fn sat_out_away_or_joining_not_counted_though_the_media_plays_on_p7() {
        let mut w = WatchSession::new();
        let t = run(&mut w, 0, 0.0, 120, true, true); // in for two minutes
        let _ = run(&mut w, t, 120.0, 1200, true, false); // sat out for the rest
        assert_close(w.time_in, 120.0, 2.0);
        assert_eq!(w.verdict(EP, None).outcome, WatchOutcome::Partial);
        assert_close(w.furthest, 120.0, 1.0);
    }

    #[test]
    fn a_stall_longer_than_the_gap_adds_nothing() {
        let mut w = WatchSession::new();
        w.sample(0.0, true, true, at(0));
        w.sample(30.0, true, true, at(30));
        assert_eq!(w.time_in, 0.0);
    }

    #[test]
    fn drift_corrections_and_small_seeks_while_watching_do_not_cost_time_p9() {
        let mut w = WatchSession::new();
        let mut pos = 0.0f64;
        for i in 0..=1200i64 {
            // Every 7 s the player is corrected half a second back or ahead.
            if i % 7 == 0 {
                pos += if i % 14 == 0 { 0.5 } else { -0.5 };
            }
            w.sample(pos, true, true, at(i));
            pos += 1.0;
        }
        assert_close(w.time_in, 1200.0, 1.0);
        assert_eq!(w.verdict(EP, None).outcome, WatchOutcome::Played);
    }

    #[test]
    fn played_70_percent_of_the_runtime_or_ending_reached_after_40_percent() {
        let mut full = WatchSession::new();
        run(&mut full, 0, 0.0, 1200, true, true); // 83 %
        assert_eq!(full.verdict(EP, Some(ED)).outcome, WatchOutcome::Played);

        // The opening and the ending skipped, stopped at the ED: Jellyfin's
        // own rule (past 90 %) would count it too.
        let mut skipped = WatchSession::new();
        let t = run(&mut skipped, 0, 0.0, 90, true, true);
        let _ = run(&mut skipped, t, 180.0, 1170, true, true); // to the ED start
        assert_eq!(skipped.verdict(EP, Some(ED)).outcome, WatchOutcome::Played);
        assert_eq!(skipped.verdict(EP, None).outcome, WatchOutcome::Played);

        let mut half = WatchSession::new();
        let t = run(&mut half, 0, 0.0, 800, true, true); // 56 %, then a skip to the ED
        run(&mut half, t, ED, 5, true, true);
        assert_eq!(half.verdict(EP, Some(ED)).outcome, WatchOutcome::Played);
    }

    #[test]
    fn skipping_around_or_a_screenshot_visit_never_counts() {
        // Through the whole episode in 30 s jumps, 2 s at each stop.
        let mut hops = WatchSession::new();
        let mut t = 0i64;
        let mut p = 0.0f64;
        while p < EP {
            t = run(&mut hops, t, p, 2, true, true);
            p += 30.0;
        }
        assert!(hops.furthest > ED);
        assert!(!hops.verdict(EP, Some(ED)).watched());

        let mut shot = WatchSession::new();
        run(&mut shot, 0, 700.0, 20, true, true);
        assert_eq!(shot.verdict(EP, None).outcome, WatchOutcome::Peek);

        // A quarter watched, then a jump to the end: part way, not played.
        let mut jumped = WatchSession::new();
        let t = run(&mut jumped, 0, 0.0, 400, true, true);
        run(&mut jumped, t, EP - 5.0, 5, true, true);
        assert_eq!(jumped.verdict(EP, Some(ED)).outcome, WatchOutcome::Partial);
    }

    #[test]
    fn played_before_stays_played_however_little_was_watched() {
        let mut w = WatchSession::new().played_before(true);
        run(&mut w, 0, 700.0, 30, true, true);
        assert_eq!(w.verdict(EP, Some(ED)).outcome, WatchOutcome::KeepPlayed);
        assert!(w.verdict(EP, None).watched());
    }

    #[test]
    fn a_resume_continues_the_earlier_watch() {
        let mut resumed = WatchSession::new().resume_before(600.0);
        run(&mut resumed, 0, 590.0, 800, true, true); // from the resume point to the end
        assert_close(resumed.credited(), 1400.0, 2.0);
        assert_eq!(resumed.verdict(EP, None).outcome, WatchOutcome::Played);

        // Played from the start again: the earlier part is not counted twice.
        let mut again = WatchSession::new().resume_before(600.0);
        run(&mut again, 0, 0.0, 300, true, true);
        assert_close(again.credited(), 300.0, 2.0);
    }

    #[test]
    fn a_peek_leaves_nothing_and_part_way_resumes_at_the_last_position() {
        let mut peek = WatchSession::new().resume_before(300.0);
        run(&mut peek, 0, 900.0, 90, true, true);
        assert_eq!(peek.verdict(EP, None).outcome, WatchOutcome::Peek);

        let mut movie = WatchSession::new();
        run(&mut movie, 0, 0.0, 300, true, true); // 5 min of 2 h: under 5 %
        assert_eq!(movie.verdict(7200.0, None).outcome, WatchOutcome::Peek);

        let mut part = WatchSession::new();
        let t = run(&mut part, 0, 0.0, 500, true, true);
        part.sample(450.0, false, true, at(t));
        let v = part.verdict(EP, None);
        assert_eq!(v.outcome, WatchOutcome::Partial);
        assert_eq!(v.resume_at, Some(450.0));

        // A 3 min clip: half of it is not a peek.
        let mut clip = WatchSession::new();
        run(&mut clip, 0, 0.0, 90, true, true);
        assert_eq!(clip.verdict(180.0, None).outcome, WatchOutcome::Partial);
    }

    #[test]
    fn an_unknown_runtime_never_makes_it_played() {
        let mut w = WatchSession::new();
        run(&mut w, 0, 0.0, 1000, true, true);
        assert_eq!(w.verdict(0.0, None).outcome, WatchOutcome::Partial);
    }

    #[test]
    fn verdict_display_matches_dart_to_string() {
        let mut w = WatchSession::new();
        let t = run(&mut w, 0, 0.0, 500, true, true);
        w.sample(450.0, false, true, at(t));
        let v = w.verdict(EP, None);
        assert_eq!(format!("{v}"), "WatchVerdict(partial, 450.0)");

        let keep = WatchSession::new().played_before(true).verdict(EP, None);
        assert_eq!(format!("{keep}"), "WatchVerdict(keepPlayed)");

        let peek = WatchSession::new().verdict(EP, None);
        assert_eq!(format!("{peek}"), "WatchVerdict(peek)");
    }
}
