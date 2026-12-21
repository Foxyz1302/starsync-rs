//! Pure group-sync rules shared by client and server: the drift
//! correction decision, the buffer the group gate needs, and the
//! behind-live math.
//!
//! Dart sources:
//!
//! - `packages/core/lib/src/sync_engine.dart:40-47` — `Correction` /
//!   `correctionFor` (thresholds `RelayConstants.driftSeekThresholdSecs`
//!   5.0 and `slowDownThresholdSecs` 1.5, `constants.dart:54-55`; both
//!   already in [`crate::constants`]).
//! - `apps/desktop/lib/src/sync/state_diff.dart:137-164` — the
//!   sustained-drift seek (2 s window, `:53`) and the slow-down latch
//!   (level out inside 0.1 s, `:139`), extracted here as
//!   [`DriftTracker`] so [`crate::state_diff::StateDiff`] is a thin
//!   branch sequence over it.
//! - `packages/core/lib/src/protocol.dart:1263-1271` —
//!   `StateBroadcast.bufferNeedAt` (4 s `minBufferSecs`, near the end
//!   what is left minus 2 s `endSlackSecs`, floor 0, 0 once finished,
//!   1 s on a live stream).
//! - `packages/core/lib/src/protocol.dart:1319-1323` —
//!   `StateBroadcast.liveBehindAt`.
//!
//! All times are injected epoch milliseconds (server clock, as
//! `ClockSync::server_now` produces). Nothing reads a wall clock.

use crate::constants::{
    DRIFT_SEEK_THRESHOLD_SECS, END_SLACK_SECS, LIVE_MIN_BUFFER_SECS, MIN_BUFFER_SECS,
    SLOW_DOWN_RATE, SLOW_DOWN_THRESHOLD_SECS,
};
use crate::protocol::StateBroadcast;
use crate::time::parse_iso8601_utc_ms;

/// How long a >threshold drift must persist before it seeks
/// (`StateDiff.debounceWindow`, `state_diff.dart:53`): 2 s.
/// ARCHITECTURE says "over 5 s for more than 2 s", but the code seeks
/// at exactly 2 s (`< debounceWindow` fails the wait, `:152`); the
/// code is what's ported.
pub const DRIFT_DEBOUNCE_MS: i64 = 2_000;

/// Below this signed drift a latched slow-down levels out
/// (`state_diff.dart:139`).
const LEVEL_OUT_SECS: f64 = 0.1;

/// What correction_for decided (Dart `Correction`, `sync_engine.dart:40`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Correction {
    None,
    SlowDown,
    Seek,
}

/// The one-step drift decision (Dart `correctionFor`,
/// `sync_engine.dart:42-47`): `drift > 5` in magnitude seeks,
/// `drift > 1.5` ahead slows down, everything else (exactly 5.0,
/// exactly 1.5, behind by less than the seek threshold) is none.
/// Drift is `own - server`; ahead positive.
pub fn correction_for(own_position: f64, server_position: f64) -> Correction {
    let drift = own_position - server_position;
    if drift.abs() > DRIFT_SEEK_THRESHOLD_SECS {
        Correction::Seek
    } else if drift > SLOW_DOWN_THRESHOLD_SECS {
        Correction::SlowDown
    } else {
        Correction::None
    }
}

/// The buffer the group gate needs at [position_secs] of a VOD media
/// of [media_duration_secs] (the tail of Dart `bufferNeedAt`,
/// `protocol.dart:1263-1271`): full 4 s, less near the end (what is
/// left minus 2 s slack, floored at 0 — mpv cannot buffer past the
/// end); an unknown duration (<= 0) needs the full 4 s.
pub fn buffer_need(media_duration_secs: f64, position_secs: f64) -> f64 {
    if media_duration_secs <= 0.0 {
        return MIN_BUFFER_SECS;
    }
    (media_duration_secs - position_secs - END_SLACK_SECS).clamp(0.0, MIN_BUFFER_SECS)
}

/// [`buffer_need`] for a whole broadcast (Dart `bufferNeedAt`,
/// `protocol.dart:1263-1271`): 0 once `finished`, the 1 s
/// `liveMinBufferSecs` on a live stream, otherwise the VOD rule at
/// the extrapolated position (while `playing` the position has moved
/// on since `serverTime`; Dart counts whole milliseconds here).
///
/// An unparseable `serverTime` counts as "just stamped" (moved 0);
/// Dart instead defaults a garbage `serverTime` to now at parse time
/// (`protocol.dart:1377`), the same effect at the moment of parsing.
pub fn buffer_need_at(state: &StateBroadcast, server_now_ms: i64) -> f64 {
    if state.transport == "finished" {
        return 0.0;
    }
    if state.media.as_ref().is_some_and(|media| media.live) {
        return LIVE_MIN_BUFFER_SECS;
    }
    let duration = state.media.as_ref().map_or(0.0, |media| media.duration);
    let moved = if state.transport == "playing" {
        match parse_iso8601_utc_ms(&state.server_time) {
            Some(server_ms) => (server_now_ms - server_ms).max(0) as f64 / 1_000.0,
            None => 0.0,
        }
    } else {
        0.0
    };
    buffer_need(duration, state.position + moved)
}

/// How far the group's point of a live stream is behind its live
/// point now (Dart `liveBehindAt`, `protocol.dart:1319-1323`): the
/// stamped `behind`, growing at 1 s/s while `held` past a real point
/// (`position > 0`); the stamped value in every other transport.
/// An unparseable `serverTime` reads as just-stamped (see
/// [`buffer_need_at`]).
pub fn live_behind_at(state: &StateBroadcast, server_now_ms: i64) -> f64 {
    if state.transport != "held" || state.position <= 0.0 {
        return state.behind;
    }
    match parse_iso8601_utc_ms(&state.server_time) {
        Some(server_ms) => {
            let since_ms = (server_now_ms - server_ms).max(0);
            state.behind + since_ms as f64 / 1_000.0
        }
        None => state.behind,
    }
}

/// What a [`DriftTracker`] asks the player to do (the outputs of
/// `state_diff.dart:137-164`, as an action instead of a
/// `PlayerAction` append).
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum DriftAction {
    None,
    Seek(f64),
    SetRate(f64),
}

/// The sustained-drift / slow-down latch from `StateDiff.diff`
/// (`state_diff.dart:137-164`), with injected timestamps:
///
/// - ahead by more than 1.5 s latches [`crate::constants::SLOW_DOWN_RATE`]
///   (0.95) immediately, and stays latched (saying nothing) until
///   drift < 0.1, including when a stall skips past the room clock;
/// - a seek-grade drift (> 5 s either way) starts a timer for the
///   current event and only seeks once the same event has deviated
///   for [`DRIFT_DEBOUNCE_MS`] (2 s) — a user scrub is not yanked back
///   before the user-seek detector runs; at exactly 2 s it seeks
///   (Dart compares `< debounceWindow`);
/// - anything else clears the deviation timer.
#[derive(Debug, Clone)]
pub struct DriftTracker {
    slowing: bool,
    deviating_since_ms: Option<i64>,
    deviating_event_id: i64,
    debounce_window_ms: i64,
}

impl Default for DriftTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl DriftTracker {
    pub fn new() -> Self {
        Self {
            slowing: false,
            deviating_since_ms: None,
            deviating_event_id: -1,
            debounce_window_ms: DRIFT_DEBOUNCE_MS,
        }
    }

    pub fn with_debounce_ms(debounce_window_ms: i64) -> Self {
        Self {
            debounce_window_ms,
            ..Self::new()
        }
    }

    /// Whether the slow-down latch is on (Dart `StateDiff.slowing`).
    pub fn slowing(&self) -> bool {
        self.slowing
    }

    /// Full reset (Dart `StateDiff.reset`, `state_diff.dart:168-175`:
    /// latch off, no pending deviation, event forgotten).
    pub fn reset(&mut self) {
        self.slowing = false;
        self.deviating_since_ms = None;
        self.deviating_event_id = -1;
    }

    /// The branch resets Dart does on an event/transport/media/
    /// finished change (`state_diff.dart:73-74, 93-94, 116-117,
    /// 129-130`): latch off and deviation timer cleared. The
    /// deviating event number is kept, as in Dart (it is inert: a
    /// null timer restarts on the next seek-grade drift regardless).
    pub fn clear_correction_state(&mut self) {
        self.slowing = false;
        self.deviating_since_ms = None;
    }

    /// Only the deviation timer cleared (Dart's first-broadcast
    /// branch, `state_diff.dart:108`).
    pub fn clear_deviation(&mut self) {
        self.deviating_since_ms = None;
    }

    /// One heartbeat's decision (`state_diff.dart:137-164`). [now_ms]
    /// is server time; [event_id] is the broadcast's, so a deviation
    /// never carries across events.
    pub fn evaluate(
        &mut self,
        own_position: f64,
        server_position: f64,
        event_id: i64,
        now_ms: i64,
    ) -> DriftAction {
        let drift = own_position - server_position;
        if self.slowing {
            if drift < LEVEL_OUT_SECS {
                self.slowing = false;
                return DriftAction::SetRate(1.0);
            }
            return DriftAction::None;
        }
        match correction_for(own_position, server_position) {
            Correction::Seek => {
                if self.deviating_event_id != event_id || self.deviating_since_ms.is_none() {
                    self.deviating_event_id = event_id;
                    self.deviating_since_ms = Some(now_ms);
                    return DriftAction::None;
                }
                let since = self.deviating_since_ms.unwrap_or(now_ms);
                if now_ms - since < self.debounce_window_ms {
                    return DriftAction::None;
                }
                self.deviating_since_ms = None;
                DriftAction::Seek(server_position)
            }
            Correction::SlowDown => {
                self.deviating_since_ms = None;
                self.slowing = true;
                DriftAction::SetRate(SLOW_DOWN_RATE)
            }
            Correction::None => {
                self.deviating_since_ms = None;
                DriftAction::None
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{Media, StateBroadcast};
    use crate::time::parse_iso8601_utc_ms;

    const T0_TEXT: &str = "2026-01-01T12:00:00Z";

    fn t0() -> i64 {
        parse_iso8601_utc_ms(T0_TEXT).unwrap()
    }

    fn state(transport: &str, position: f64, media: Option<Media>) -> StateBroadcast {
        StateBroadcast {
            transport: transport.to_string(),
            position,
            server_time: T0_TEXT.to_string(),
            media,
            ..StateBroadcast::default()
        }
    }

    #[test]
    fn correction_boundaries_are_strict() {
        // Exactly at the thresholds: no seek at 5.0 (it is ahead, so
        // slow-down), no slow-down at 1.5.
        assert_eq!(correction_for(15.0, 10.0), Correction::SlowDown);
        assert_eq!(correction_for(5.0, 10.0), Correction::None);
        assert_eq!(correction_for(11.5, 10.0), Correction::None);
        assert_eq!(correction_for(11.500_001, 10.0), Correction::SlowDown);
        assert_eq!(correction_for(15.000_001, 10.0), Correction::Seek);
        assert_eq!(correction_for(4.999_999, 10.0), Correction::Seek);
        assert_eq!(correction_for(10.0, 10.0), Correction::None);
        // Behind by a little is left alone (the player catches up).
        assert_eq!(correction_for(9.0, 10.0), Correction::None);
    }

    #[test]
    fn slow_down_latches_until_level() {
        let mut drift = DriftTracker::new();
        let at = t0();
        assert_eq!(drift.evaluate(13.0, 10.0, 1, at), DriftAction::SetRate(0.95));
        assert!(drift.slowing());
        // Still ahead: latched, silent.
        assert_eq!(drift.evaluate(12.0, 10.0, 1, at), DriftAction::None);
        assert_eq!(drift.evaluate(10.2, 10.0, 1, at), DriftAction::None);
        assert_eq!(drift.evaluate(10.05, 10.0, 1, at), DriftAction::SetRate(1.0));
        assert!(!drift.slowing());
    }

    #[test]
    fn stall_past_the_room_clock_restores_rate_then_allows_correction() {
        let mut drift = DriftTracker::new();
        let at = t0();
        assert_eq!(drift.evaluate(13., 10., 1, at), DriftAction::SetRate(0.95));
        assert_eq!(drift.evaluate(13., 20., 1, at + 10000), DriftAction::SetRate(1.0));
        assert!(!drift.slowing());
        assert_eq!(drift.evaluate(14., 21., 1, at + 11000), DriftAction::None);
        assert_eq!(drift.evaluate(16., 23., 1, at + 13000), DriftAction::Seek(23.));
    }

    #[test]
    fn seek_needs_the_same_event_deviating_for_two_seconds() {
        let mut drift = DriftTracker::new();
        let at = t0();
        // First sighting: timer starts, nothing.
        assert_eq!(drift.evaluate(120.0, 100.0, 5, at), DriftAction::None);
        // 1.9 s later: still waiting.
        assert_eq!(drift.evaluate(120.0, 100.0, 5, at + 1_900), DriftAction::None);
        // Exactly 2 s: Dart's `< debounceWindow` lets it through.
        assert_eq!(drift.evaluate(120.0, 100.0, 5, at + 2_000), DriftAction::Seek(100.0));
        // The timer was consumed; a fresh deviation restarts it.
        assert_eq!(drift.evaluate(120.0, 100.0, 5, at + 2_000), DriftAction::None);
        // A new event restarts the timer too (no cross-event carry).
        assert_eq!(drift.evaluate(120.0, 100.0, 6, at + 5_000), DriftAction::None);
        assert_eq!(drift.evaluate(120.0, 100.0, 6, at + 7_100), DriftAction::Seek(100.0));
    }

    #[test]
    fn small_drift_clears_a_pending_deviation() {
        let mut drift = DriftTracker::new();
        let at = t0();
        assert_eq!(drift.evaluate(120.0, 100.0, 5, at), DriftAction::None);
        assert_eq!(drift.evaluate(101.0, 100.0, 5, at + 1_000), DriftAction::None);
        // Timer restarted from the return to big drift.
        assert_eq!(drift.evaluate(120.0, 100.0, 5, at + 1_500), DriftAction::None);
        assert_eq!(drift.evaluate(120.0, 100.0, 5, at + 3_400), DriftAction::None);
        assert_eq!(drift.evaluate(120.0, 100.0, 5, at + 3_500), DriftAction::Seek(100.0));
    }

    #[test]
    fn clear_and_reset_drop_the_latch() {
        let mut drift = DriftTracker::new();
        let at = t0();
        drift.evaluate(13.0, 10.0, 1, at);
        drift.clear_correction_state();
        assert!(!drift.slowing());
        // Not latched any more: the same drift slows down afresh.
        assert_eq!(drift.evaluate(13.0, 10.0, 1, at), DriftAction::SetRate(0.95));
        drift.reset();
        assert!(!drift.slowing());
    }

    #[test]
    fn buffer_need_full_then_slack_then_floor() {
        // Mid-media: full need. Unknown duration: full need.
        assert_eq!(buffer_need(1_000.0, 10.0), 4.0);
        assert_eq!(buffer_need(0.0, 10.0), 4.0);
        // Near the end: remaining - 2 (`endSlackSecs`).
        assert_eq!(buffer_need(100.0, 95.0), 3.0);
        assert_eq!(buffer_need(100.0, 97.0), 1.0);
        assert_eq!(buffer_need(100.0, 98.0), 0.0);
        assert_eq!(buffer_need(100.0, 120.0), 0.0);
        assert_eq!(buffer_need(10.0, 0.0), 4.0);
    }

    #[test]
    fn buffer_need_at_covers_finished_live_and_extrapolation() {
        let vod = Some(Media {
            duration: 100.0,
            ..Media::default()
        });
        // Held: position as stamped.
        assert_eq!(buffer_need_at(&state("held", 95.0, vod.clone()), t0()), 3.0);
        // Playing 2 s past serverTime: 97 s in, need 1.
        assert_eq!(buffer_need_at(&state("playing", 95.0, vod.clone()), t0() + 2_000), 1.0);
        // Finished: nothing.
        assert_eq!(buffer_need_at(&state("finished", 95.0, vod.clone()), t0()), 0.0);
        // Live: the live floor regardless of the rest.
        let live = Some(Media {
            live: true,
            ..Media::default()
        });
        assert_eq!(buffer_need_at(&state("held", 95.0, live), t0()), LIVE_MIN_BUFFER_SECS);
        // No media at all: full need.
        assert_eq!(buffer_need_at(&state("held", 0.0, None), t0()), 4.0);
    }

    #[test]
    fn live_behind_grows_only_while_held_past_a_point() {
        let mut held = state("held", 4_200.0, None);
        held.behind = 12.0;
        assert_eq!(live_behind_at(&held, t0()), 12.0);
        assert_eq!(live_behind_at(&held, t0() + 30_000), 42.0);
        // A clock behind serverTime never grows it backwards.
        assert_eq!(live_behind_at(&held, t0() - 5_000), 12.0);
        // Playing: the stamped value (the point runs with the clock).
        let mut playing = state("playing", 4_200.0, None);
        playing.behind = 12.0;
        assert_eq!(live_behind_at(&playing, t0() + 30_000), 12.0);
        // Held at 0: no live point yet, stamped value.
        let mut zero = state("held", 0.0, None);
        zero.behind = 12.0;
        assert_eq!(live_behind_at(&zero, t0() + 30_000), 12.0);
    }
}
