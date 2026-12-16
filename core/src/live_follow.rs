//! Keeping this player on the group's live point (Dart
//! `apps/desktop/lib/src/sync/live_follow.dart`): every player plays
//! the same moment of the stream, measured in the stream's own time
//! (mpv's `time-pos` plus `demuxer-start-time`), not at its own
//! distance from its own edge. Within [`LiveFollow::DEAD_BAND`] nothing
//! happens; up to [`LiveFollow::SEEK_OVER`] off the rate goes
//! [`LiveFollow::RATE_STEP`] up or down; further off it seeks, but only
//! inside what mpv holds, then lets the seek land for
//! [`LiveFollow::SETTLE_MS`]. A point beyond its cache it cannot reach
//! plays on where it is, or, more than [`LiveFollow::RELOAD_OVER`]
//! behind, asks for a fresh open. A point before its cache (a rewind)
//! asks to open at when the stream lets it rewind. Paused, it only
//! seeks, past [`LiveFollow::PAUSED_SEEK_OVER`].
//!
//! Times are injected epoch milliseconds (local clock, as Dart's
//! `DateTime.now()` arguments). `stream time` is f64 seconds; player
//! time is stream time minus `start` (the stream time of the player's
//! 0, mpv's `demuxer-start-time`).

use crate::media_marks::{CachedRanges, format_clock};
use crate::protocol::StateBroadcast;
use crate::state_diff::{PlayerAction, server_position_at};
use crate::sync_rules::live_behind_at;

/// Behind live by less than this is at live (Dart `atLiveSecs`,
/// controls_layout.dart:257): Go live does not show, the time reads
/// LIVE and the red dot is on.
pub const AT_LIVE_SECS: f64 = 1.0;

/// A live stream's time: LIVE at live, else how far behind it
/// ("−2:30", Dart `liveTimeText`, controls_layout.dart:260-261; the
/// minus is U+2212, the duration rounds to whole milliseconds).
pub fn live_time_text(behind: f64) -> String {
    if behind < AT_LIVE_SECS {
        "LIVE".to_owned()
    } else {
        let millis = (behind * 1000.0).round() as i64;
        format!("\u{2212}{}", format_clock(millis as f64 / 1000.0))
    }
}

/// Whether the group watches behind live enough for Go live to show
/// (Dart `behindLive`, controls_model.dart:86).
pub fn behind_live(behind: f64) -> bool {
    behind >= AT_LIVE_SECS
}

/// The live point of [state] at [server_now_ms] (Dart
/// `SessionCoordinator._liveTopOf`, session_coordinator.dart:292):
/// where the group would be without a rewind or a pause — the group
/// point now plus how far behind live it is.
pub fn live_top_of(state: &StateBroadcast, server_now_ms: i64) -> f64 {
    server_position_at(state, server_now_ms) + live_behind_at(state, server_now_ms)
}

/// Whether a live seek to [stream_time] goes back to live (Dart
/// `seekLive`'s `toLive`, session_coordinator.dart:1379): at or past
/// the live point minus 1 s.
pub fn seek_goes_live(state: &StateBroadcast, stream_time: f64, server_now_ms: i64) -> bool {
    stream_time >= live_top_of(state, server_now_ms) - 1.0
}

/// The point this player seeks to for a live seek to [stream_time]
/// (Dart `seekLive`/`_seekLiveHere`, session_coordinator.dart:1375-1385):
/// `None` when the seek moves nobody (the broadcast is not live or is
/// finished, the time is not positive/finite, or — unless it goes
/// live — there is no window to rewind in); the live top when it goes
/// live; otherwise the time clamped up to `state.liveFrom`, the
/// oldest moment every member can rewind to (the seek floor).
pub fn clamp_live_seek(
    state: &StateBroadcast,
    stream_time: f64,
    server_now_ms: i64,
) -> Option<f64> {
    if !state.media.as_ref().is_some_and(|m| m.live)
        || state.transport == "finished"
        || !stream_time.is_finite()
        || stream_time <= 0.0
    {
        return None;
    }
    let top = live_top_of(state, server_now_ms);
    if stream_time >= top - 1.0 {
        Some(top)
    } else if state.live_from <= 0.0 {
        None
    } else {
        Some(stream_time.max(state.live_from))
    }
}

/// Whether a player's length keeps growing like a live stream's:
/// [seen] the durations it reported, in order. Three rises of at
/// least half a second each (a file's length may be corrected once or
/// twice while it opens, never like that). Dart `growsLikeLive`,
/// live_follow.dart:111-117.
pub fn grows_like_live(seen: &[f64]) -> bool {
    let mut rises = 0;
    for i in 1..seen.len() {
        if seen[i] - seen[i - 1] >= 0.5 {
            rises += 1;
        }
    }
    rises >= 3
}

/// What [`LiveFollow::step`] asks of the player (Dart `LiveStep`):
/// [actions](LiveStep::actions) (a seek in player time, a rate), or
/// [reload](LiveStep::reload) (the live point is out of anything this
/// player holds: only an open at it gets there).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct LiveStep {
    pub actions: Vec<PlayerAction>,
    pub reload: bool,
}

/// Keeps this player on the group's live point (Dart `LiveFollow`,
/// live_follow.dart:23-105).
#[derive(Debug, Clone)]
pub struct LiveFollow {
    rate: f64,
    seek_at_ms: Option<i64>,
}

impl Default for LiveFollow {
    fn default() -> Self {
        Self::new()
    }
}

impl LiveFollow {
    /// Within this much (seconds) of the group point: nothing.
    pub const DEAD_BAND: f64 = 0.08;
    /// Up to this much off, the rate corrects instead of a seek.
    pub const SEEK_OVER: f64 = 1.0;
    /// The rate step up/down inside [`Self::SEEK_OVER`].
    pub const RATE_STEP: f64 = 0.03;
    /// More than this far behind its cache, it asks for a fresh open.
    pub const RELOAD_OVER: f64 = 20.0;
    /// Paused: only seek past this much off (a seek there shows
    /// nothing moving).
    pub const PAUSED_SEEK_OVER: f64 = 0.25;
    /// After a seek: this long for it to land before the next step.
    pub const SETTLE_MS: i64 = 2_000;
    // Seeks keep this far inside the cached range's end (mpv stalls on
    // a seek to the very last cached frame).
    const END_GUARD: f64 = 0.5;

    pub fn new() -> Self {
        Self { rate: 1.0, seek_at_ms: None }
    }

    /// The rate this follower last set.
    pub fn rate(&self) -> f64 {
        self.rate
    }

    /// A new player or media: nothing set yet (Dart `reset`).
    pub fn reset(&mut self) {
        self.rate = 1.0;
        self.seek_at_ms = None;
    }

    /// This member seeked its player itself at [now_ms] (ahead of the
    /// server's state, which still has the old point for a moment):
    /// it lands first (Dart `noteSeek`).
    pub fn note_seek(&mut self, now_ms: i64) {
        self.seek_at_ms = Some(now_ms);
    }

    /// The group's point moved (someone else's seek, a pause, a play):
    /// no waiting for an earlier seek to land, the new point counts
    /// at once (Dart `moved`).
    pub fn moved(&mut self) {
        self.seek_at_ms = None;
    }

    /// Whether mpv's cache ([cached], player time) holds [at] (player
    /// time), far enough inside its end for a seek to land (Dart
    /// `LiveFollow.holds`, live_follow.dart:56-57).
    pub fn holds(cached: &CachedRanges, at: f64) -> bool {
        cached
            .ranges
            .iter()
            .any(|&(start, end)| at >= start && at <= end - Self::END_GUARD)
    }

    /// One follow step (Dart `step`, live_follow.dart:64-104).
    ///
    /// [group]: the live point now (stream time; `None` while the
    /// server has none). [own]: this player's position in stream
    /// time; [start]: the stream time of the player's 0. [cached]:
    /// what mpv holds, in player time. [rewind]: the stream can be
    /// opened further back. [paused]: the group's point is held there.
    pub fn step(
        &mut self,
        group: Option<f64>,
        own: f64,
        start: f64,
        cached: &CachedRanges,
        now_ms: i64,
        rewind: bool,
        paused: bool,
    ) -> LiveStep {
        let mut out: Vec<PlayerAction> = Vec::new();
        // Dart's setRate closure: emit only on change.
        macro_rules! set_rate {
            ($r:expr) => {{
                let r = $r;
                if r != self.rate {
                    self.rate = r;
                    out.push(PlayerAction::Rate(r));
                }
            }};
        }

        let Some(group) = group else {
            set_rate!(1.0);
            return LiveStep { actions: out, reload: false };
        };
        if let Some(seek_at) = self.seek_at_ms {
            if now_ms - seek_at < Self::SETTLE_MS {
                return LiveStep { actions: out, reload: false };
            }
        }
        let err = own - group;
        if err.abs() <= Self::DEAD_BAND || (paused && err.abs() <= Self::PAUSED_SEEK_OVER) {
            set_rate!(1.0);
        } else if !paused && err.abs() <= Self::SEEK_OVER {
            set_rate!(if err > 0.0 { 1.0 - Self::RATE_STEP } else { 1.0 + Self::RATE_STEP });
        } else {
            let target = group - start;
            let reachable = Self::holds(cached, target);
            set_rate!(1.0);
            if reachable {
                self.seek_at_ms = Some(now_ms);
                out.push(PlayerAction::Seek(target));
            } else if err < -Self::RELOAD_OVER || (rewind && err > 0.0) {
                self.seek_at_ms = Some(now_ms);
                return LiveStep { actions: out, reload: true };
            }
        }
        LiveStep { actions: out, reload: false }
    }
}

/// A live stream's seek bar (Dart `LiveBar`, live_follow.dart:119-155):
/// its window from [from](LiveBar::from) (stream time, the oldest
/// moment every member reaches) to the live point, [length] long;
/// this player at [position] in it and what it holds ([cached]), both
/// from the window's start. All lengths in seconds, rounded to
/// microseconds as Dart's `Duration`s are.
#[derive(Debug, Clone, PartialEq)]
pub struct LiveBar {
    pub from: f64,
    pub length: f64,
    pub position: f64,
    pub cached: CachedRanges,
}

impl LiveBar {
    /// [top]: the live point; [own]: this player's position, [start]
    /// its 0, [cached] in player time (the rest in stream time).
    /// Dart `LiveBar.of`, live_follow.dart:132-151.
    pub fn of(from: f64, top: f64, own: f64, start: f64, cached: &CachedRanges) -> Self {
        let span = if top > from { top - from } else { 0.0 };
        let d = |secs: f64| ((secs.clamp(0.0, span)) * 1_000_000.0).round() / 1_000_000.0;
        let shift = start - from;
        let ranges = cached
            .ranges
            .iter()
            .filter(|&&(_, end)| end + shift > 0.0)
            .map(|&(s, e)| (d(s + shift), d(e + shift)))
            .collect();
        LiveBar {
            from,
            length: d(span),
            position: d(own - from),
            cached: CachedRanges { ranges, to_end: cached.to_end },
        }
    }

    /// The stream time at [at] on the bar (seconds from its start).
    pub fn stream_time(&self, at: f64) -> f64 {
        self.from + at
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::Media;

    // The player holds 0..40 s of its own time; its 0 is stream time 1000
    // (the Dart live_follow_test.dart fixture).
    fn cache() -> CachedRanges {
        CachedRanges { ranges: vec![(0.0, 40.0)], to_end: false }
    }

    const T0: i64 = 1_767_225_600_000; // 2026-01-01T00:00:00Z

    fn step(f: &mut LiveFollow, group: Option<f64>, own: f64) -> LiveStep {
        f.step(group, own, 1000.0, &cache(), T0, false, false)
    }

    fn step_at(f: &mut LiveFollow, group: Option<f64>, own: f64, now_ms: i64) -> LiveStep {
        f.step(group, own, 1000.0, &cache(), now_ms, false, false)
    }

    fn seek_positions(actions: &[PlayerAction]) -> Vec<f64> {
        actions
            .iter()
            .filter_map(|a| match a {
                PlayerAction::Seek(p) => Some(*p),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn no_live_point_yet_plays_at_its_own_rate() {
        let mut f = LiveFollow::new();
        assert!(step(&mut f, None, 1010.0).actions.is_empty());
        assert!(!step(&mut f, None, 1010.0).reload);
    }

    #[test]
    fn near_the_rate_goes_a_little_up_or_down_back_to_one_once_level() {
        let mut f = LiveFollow::new();
        assert!(step(&mut f, Some(1020.0), 1020.03).actions.is_empty(), "within the dead band");
        assert_eq!(
            step(&mut f, Some(1020.0), 1020.4).actions,
            vec![PlayerAction::Rate(1.0 - LiveFollow::RATE_STEP)]
        );
        assert!(step(&mut f, Some(1020.0), 1020.3).actions.is_empty(), "already slowed");
        assert_eq!(
            step(&mut f, Some(1020.0), 1019.5).actions,
            vec![PlayerAction::Rate(1.0 + LiveFollow::RATE_STEP)]
        );
        assert_eq!(
            step(&mut f, Some(1020.0), 1020.01).actions,
            vec![PlayerAction::Rate(1.0)]
        );
    }

    #[test]
    fn far_a_seek_in_its_own_time_inside_the_cache_then_time_to_land() {
        let mut f = LiveFollow::new();
        assert_eq!(seek_positions(&step(&mut f, Some(1030.0), 1010.0).actions), vec![30.0]);
        assert!(
            step_at(&mut f, Some(1030.0), 1010.0, T0 + 1_000).actions.is_empty(),
            "landing"
        );
        assert!(!seek_positions(&step_at(&mut f, Some(1030.0), 1010.0, T0 + 3_000).actions).is_empty());
    }

    #[test]
    fn a_point_past_its_cache_plays_on_or_opens_afresh_when_far_behind() {
        let mut f = LiveFollow::new();
        let late = step(&mut f, Some(1041.0), 1038.0);
        assert!(seek_positions(&late.actions).is_empty(), "a CDN edge a little late: as near as it can");
        assert!(!late.reload);
        assert!(step(&mut f, Some(1080.0), 1040.0).reload);
    }

    #[test]
    fn a_point_before_its_cache_rewinds_only_when_the_stream_can_be_rewound() {
        let mut f = LiveFollow::new();
        let s = f.step(Some(900.0), 1010.0, 1000.0, &cache(), T0, false, false);
        assert!(!s.reload, "no window: plays on");
        assert!(seek_positions(&s.actions).is_empty());
        assert!(f.step(Some(900.0), 1010.0, 1000.0, &cache(), T0, true, false).reload);
        assert!(
            !f.step(Some(1005.0), 1010.0, 1000.0, &cache(), T0, true, false).reload,
            "in its cache: a seek"
        );
    }

    #[test]
    fn paused_no_rate_a_seek_past_a_quarter_second_an_open_when_out_of_the_cache() {
        let mut f = LiveFollow::new();
        let paused = |f: &mut LiveFollow, group: f64, own: f64, rewind: bool| {
            f.step(Some(group), own, 1000.0, &cache(), T0, rewind, true)
        };
        assert!(paused(&mut f, 1020.0, 1020.2, true).actions.is_empty(), "close enough to show the same picture");
        assert_eq!(seek_positions(&paused(&mut f, 1020.0, 1020.6, true).actions), vec![20.0],
            "within a second: a seek, not a rate (nothing plays)");
        f.reset();
        assert!(paused(&mut f, 900.0, 1020.0, true).reload, "held before its cache");
    }

    #[test]
    fn own_seek_lands_first_and_the_cache_check() {
        let mut f = LiveFollow::new();
        f.note_seek(T0);
        assert!(
            step_at(&mut f, Some(1030.0), 1010.0, T0 + 1_000).actions.is_empty(),
            "the server's state has the old point for a moment"
        );
        assert!(!seek_positions(&step_at(&mut f, Some(1030.0), 1010.0, T0 + 3_000).actions).is_empty());
        assert!(LiveFollow::holds(&cache(), 39.0));
        assert!(!LiveFollow::holds(&cache(), 39.8), "too near its end for a seek to land");
        assert!(!LiveFollow::holds(&cache(), -1.0));
    }

    #[test]
    fn moved_drops_the_settle_wait() {
        let mut f = LiveFollow::new();
        f.note_seek(T0);
        f.moved();
        assert!(!seek_positions(&step_at(&mut f, Some(1030.0), 1010.0, T0 + 100).actions).is_empty());
    }

    #[test]
    fn the_live_seek_bar_window_player_and_cache_in_it() {
        let bar = LiveBar::of(400.0, 1000.0, 950.0, 900.0, &cache());
        assert_eq!(bar.length, 600.0);
        assert_eq!(bar.position, 550.0);
        assert_eq!(bar.cached.ranges, vec![(500.0, 540.0)]);
        assert_eq!(bar.stream_time(100.0), 500.0);
    }

    #[test]
    fn a_length_that_keeps_growing_is_live_one_corrected_once_is_not() {
        assert!(grows_like_live(&[14.0, 16.0, 18.0, 20.0]));
        assert!(!grows_like_live(&[1440.0, 1441.2, 1441.2]));
        assert!(!grows_like_live(&[10.0, 10.1, 10.2, 10.3, 10.4]));
    }

    #[test]
    fn live_time_text_matches_dart() {
        // controls_model_test.dart:57-59.
        assert_eq!(live_time_text(0.4), "LIVE");
        assert_eq!(live_time_text(0.999), "LIVE");
        assert_eq!(live_time_text(150.0), "\u{2212}2:30");
        assert_eq!(live_time_text(3725.0), "\u{2212}1:02:05");
        assert!(behind_live(1.0));
        assert!(!behind_live(0.999));
    }

    fn live_state(transport: &str, position: f64, live_from: f64, behind: f64) -> StateBroadcast {
        StateBroadcast {
            transport: transport.to_string(),
            position,
            server_time: "2026-01-01T12:00:00Z".to_string(),
            media: Some(Media { live: true, ..Media::default() }),
            live_from,
            behind,
            ..StateBroadcast::default()
        }
    }

    #[test]
    fn live_top_and_seek_clamp_mirror_seek_live() {
        use crate::time::parse_iso8601_utc_ms;
        let t0 = parse_iso8601_utc_ms("2026-01-01T12:00:00Z").unwrap();
        // Playing at 42900 stamped now, 151.2 behind live: top 43051.2.
        let st = live_state("playing", 42900.0, 42172.0, 151.2);
        assert!((live_top_of(&st, t0) - 43051.2).abs() < 1e-9);
        // A rewind seek clamps up to liveFrom.
        assert_eq!(clamp_live_seek(&st, 42000.0, t0), Some(42172.0));
        assert_eq!(clamp_live_seek(&st, 42500.0, t0), Some(42500.0));
        // At/past the top minus 1 s: go live, target is the top.
        assert_eq!(clamp_live_seek(&st, 43051.2, t0), Some(43051.2));
        assert!(seek_goes_live(&st, 43050.2, t0));
        assert!(!seek_goes_live(&st, 43050.0, t0));
        // Without a window only Go live moves anyone.
        let no_window = live_state("playing", 42900.0, 0.0, 151.2);
        assert_eq!(clamp_live_seek(&no_window, 42000.0, t0), None);
        assert_eq!(clamp_live_seek(&no_window, 44000.0, t0), Some(43051.2));
        // Held: behind grows with the clock (live_behind_at), the top
        // with it; finished/non-live/bad times move nobody.
        let held = live_state("held", 42900.0, 42172.0, 151.2);
        assert!((live_top_of(&held, t0 + 30_000) - 43081.2).abs() < 1e-9);
        let fin = live_state("finished", 42900.0, 42172.0, 151.2);
        assert_eq!(clamp_live_seek(&fin, 42500.0, t0), None);
        assert_eq!(clamp_live_seek(&st, 0.0, t0), None);
        assert_eq!(clamp_live_seek(&st, f64::NAN, t0), None);
    }
}
