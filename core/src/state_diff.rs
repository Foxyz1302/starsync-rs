//! Broadcast-to-player-action diff (`StateDiff` in Dart
//! `apps/desktop/lib/src/sync/state_diff.dart`, lines 1-176; the drift
//! sub-decision at `:137-164` lives in [`crate::sync_rules::DriftTracker`]
//! and is driven from here).
//!
//! What stayed in the coordinator (not ported, needs a player/socket):
//! `SessionCoordinator._applyState`
//! (`session/session_coordinator.dart:794-883`) owns resetting the
//! diff (new member out/in, live streams, media pipeline), stripping
//! transport when [`local_play_allowed`] is false and re-seeking when
//! it flips back (`:850-866`), relay recovery (`:869`), the user-seek
//! gate's hold/echo filtering (`:873-876`, [`crate::user_seek`]), and
//! `playback.apply` itself. This module only turns (previous,
//! current) broadcasts plus the player's own position into the action
//! list, exactly as Dart's `diff` does.
//!
//! Time is injected epoch milliseconds on the *server* clock
//! (`ClockSync::server_now`, `clock_sync.rs`), because
//! `state.serverTime` is stamped by the server.

use crate::constants::DRIFT_SEEK_THRESHOLD_SECS;
use crate::protocol::StateBroadcast;
use crate::sync_rules::{DriftAction, DriftTracker};
use crate::time::parse_iso8601_utc_us;

/// One thing the diff asks the player to do (Dart's sealed
/// `PlayerAction` and its `SeekAction`/`TransportAction`/`RateAction`,
/// `state_diff.dart:3-20`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum PlayerAction {
    Seek(f64),
    Transport { playing: bool },
    Rate(f64),
}

/// Server position at [server_now_ms] (Dart `serverPositionAt`,
/// `state_diff.dart:25-29`): the stamped position, extrapolated by
/// the elapsed server time only while `playing` (a held broadcast's
/// `serverTime` stays frozen and must not extrapolate). An
/// unparseable `serverTime` reads as the stamped position; Dart
/// defaults garbage to now at parse time (`protocol.dart:1377`),
/// which likewise yields ~the stamped position at that moment.
/// Millisecond input rounds through microseconds, as Dart does.
pub fn server_position_at(state: &StateBroadcast, server_now_ms: i64) -> f64 {
    server_position_at_us(state, server_now_ms.saturating_mul(1_000))
}

/// [`server_position_at`] with microsecond server-now, for callers
/// that keep µs precision (Dart's `DateTime` difference is µs-exact).
pub fn server_position_at_us(state: &StateBroadcast, server_now_us: i64) -> f64 {
    if state.transport != "playing" {
        return state.position;
    }
    match parse_iso8601_utc_us(&state.server_time) {
        Some(server_us) => {
            state.position + (server_now_us as i128 - server_us as i128) as f64 / 1_000_000.0
        }
        None => state.position,
    }
}

/// Whether the player's own position has reached [target] (Dart
/// `seekLanded`, `state_diff.dart:31-36`): landed unless more than
/// `driftSeekThresholdSecs` (5 s) away — exactly 5 s counts as landed.
pub fn seek_landed(own_position: f64, target: f64) -> bool {
    (own_position - target).abs() <= DRIFT_SEEK_THRESHOLD_SECS
}

/// This player follows the group's play (Dart `localPlayAllowed`,
/// `state_diff.dart:40-46`): the member is in the broadcast and not
/// out/afk (its player stays at its spot). Unknown/empty member:
/// false.
pub fn local_play_allowed(state: &StateBroadcast, member_id: &str) -> bool {
    if member_id.is_empty() {
        return false;
    }
    for member in &state.members {
        if member.id == member_id {
            return !member.presence_parsed().is_out();
        }
    }
    false
}

/// At `finished`, a player at most this far behind the server's
/// position keeps playing to the end (Dart `finishSlackSecs`,
/// `state_diff.dart:50`).
pub const FINISH_SLACK_SECS: f64 = 3.0;

/// The stateful broadcast diff (Dart `StateDiff`, `state_diff.dart:52-176`).
#[derive(Debug, Clone)]
pub struct StateDiff {
    last_event_id: i64,
    last_transport: String,
    last_media_id: i64,
    drift: DriftTracker,
}

impl Default for StateDiff {
    fn default() -> Self {
        Self::new()
    }
}

impl StateDiff {
    /// Dart `StateDiff.debounceWindow` (`state_diff.dart:53`), kept
    /// named here as in Dart; the value lives in
    /// [`crate::sync_rules::DRIFT_DEBOUNCE_MS`].
    pub const DEBOUNCE_WINDOW_MS: i64 = crate::sync_rules::DRIFT_DEBOUNCE_MS;

    pub fn new() -> Self {
        Self {
            last_event_id: -1,
            last_transport: String::new(),
            last_media_id: -1,
            drift: DriftTracker::new(),
        }
    }

    /// Whether a drift slow-down is latched (Dart `StateDiff.slowing`).
    pub fn slowing(&self) -> bool {
        self.drift.slowing()
    }

    /// Forget everything (Dart `reset`, `state_diff.dart:168-175`):
    /// the next broadcast is a first one again.
    pub fn reset(&mut self) {
        self.last_event_id = -1;
        self.last_transport = String::new();
        self.last_media_id = -1;
        self.drift.reset();
    }

    /// Diff [state] against the last broadcast seen, at the player's
    /// [own_position], at server time [now_ms] (Dart `diff`,
    /// `state_diff.dart:65-166`). Branch order and emitted actions
    /// (including their order) follow Dart exactly.
    pub fn diff(
        &mut self,
        state: &StateBroadcast,
        own_position: f64,
        now_ms: i64,
    ) -> Vec<PlayerAction> {
        let mut out = Vec::new();
        let server_pos = server_position_at(state, now_ms);

        // Media swap (state_diff.dart:69-79): seek 0, pause, level rate.
        if state.media_id != self.last_media_id && self.last_media_id != -1 {
            self.last_event_id = state.event_id;
            self.last_transport = state.transport.clone();
            self.last_media_id = state.media_id;
            self.drift.clear_correction_state();
            out.push(PlayerAction::Seek(0.0));
            out.push(PlayerAction::Transport { playing: false });
            out.push(PlayerAction::Rate(1.0));
            return out;
        }

        // End of media (:81-102): everyone stops where they are; only
        // the first finished broadcast seeks (1 s before the end, for
        // a late joiner), and a player far behind the server pauses.
        if state.transport == "finished" {
            let first = self.last_event_id == -1;
            let changed = first
                || state.event_id != self.last_event_id
                || state.transport != self.last_transport;
            self.last_event_id = state.event_id;
            self.last_transport = state.transport.clone();
            self.last_media_id = state.media_id;
            self.drift.clear_correction_state();
            if !changed {
                return out;
            }
            out.push(PlayerAction::Rate(1.0));
            if first {
                out.push(PlayerAction::Seek(if server_pos > 1.0 {
                    server_pos - 1.0
                } else {
                    0.0
                }));
            }
            if first || state.position - own_position > FINISH_SLACK_SECS {
                out.push(PlayerAction::Transport { playing: false });
            }
            return out;
        }

        // First broadcast (:104-112): seek to the server position and
        // set transport to match.
        if self.last_event_id == -1 {
            self.last_event_id = state.event_id;
            self.last_transport = state.transport.clone();
            self.last_media_id = state.media_id;
            self.drift.clear_deviation();
            out.push(PlayerAction::Seek(server_pos));
            out.push(PlayerAction::Transport {
                playing: state.transport == "playing",
            });
            return out;
        }

        // New event (:114-125): a seek/swap landed — seek to the
        // computed server position at once, transport only if it flipped.
        if state.event_id != self.last_event_id {
            self.last_event_id = state.event_id;
            self.drift.clear_correction_state();
            out.push(PlayerAction::Rate(1.0));
            out.push(PlayerAction::Seek(server_pos));
            if state.transport != self.last_transport {
                self.last_transport = state.transport.clone();
                out.push(PlayerAction::Transport {
                    playing: state.transport == "playing",
                });
            }
            return out;
        }

        // Transport flip within the event (:127-135).
        if state.transport != self.last_transport {
            self.last_transport = state.transport.clone();
            self.drift.clear_correction_state();
            out.push(PlayerAction::Rate(1.0));
            out.push(PlayerAction::Transport {
                playing: state.transport == "playing",
            });
            out.push(PlayerAction::Seek(server_pos));
            return out;
        }

        // Same event, same transport: drift correction (:137-164),
        // owned by DriftTracker.
        match self
            .drift
            .evaluate(own_position, server_pos, state.event_id, now_ms)
        {
            DriftAction::None => {}
            DriftAction::Seek(position) => out.push(PlayerAction::Seek(position)),
            DriftAction::SetRate(rate) => out.push(PlayerAction::Rate(rate)),
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::Member;
    use crate::time::parse_iso8601_utc_ms;

    const T0_TEXT: &str = "2026-01-01T12:00:00Z";

    fn t0() -> i64 {
        parse_iso8601_utc_ms(T0_TEXT).unwrap()
    }

    fn state(event_id: i64, transport: &str, position: f64, media_id: i64) -> StateBroadcast {
        StateBroadcast {
            event_id,
            transport: transport.to_string(),
            position,
            server_time: T0_TEXT.to_string(),
            media_id,
            ..StateBroadcast::default()
        }
    }

    fn held() -> StateBroadcast {
        state(0, "held", 10.0, 1)
    }

    fn seeks(actions: &[PlayerAction]) -> Vec<f64> {
        actions
            .iter()
            .filter_map(|a| match a {
                PlayerAction::Seek(p) => Some(*p),
                _ => None,
            })
            .collect()
    }

    fn rates(actions: &[PlayerAction]) -> Vec<f64> {
        actions
            .iter()
            .filter_map(|a| match a {
                PlayerAction::Rate(r) => Some(*r),
                _ => None,
            })
            .collect()
    }

    fn transports(actions: &[PlayerAction]) -> Vec<bool> {
        actions
            .iter()
            .filter_map(|a| match a {
                PlayerAction::Transport { playing } => Some(*playing),
                _ => None,
            })
            .collect()
    }

    // The Dart tests (`state_diff_test.dart`) ported with the wall
    // clock replaced by the fixed T0 stamp above.

    #[test]
    fn initial_diff_seeks_to_server_position_and_sets_transport() {
        let mut diff = StateDiff::new();
        let actions = diff.diff(&held(), 0.0, t0());
        assert_eq!(seeks(&actions), vec![10.0]);
        assert_eq!(transports(&actions), vec![false]);
    }

    #[test]
    fn same_event_small_drift_does_nothing() {
        let mut diff = StateDiff::new();
        diff.diff(&held(), 0.0, t0());
        assert!(diff.diff(&held(), 10.5, t0()).is_empty());
    }

    #[test]
    fn ahead_drift_latches_slowdown_then_levels_inside_a_tenth() {
        let mut diff = StateDiff::new();
        diff.diff(&held(), 0.0, t0());
        let actions = diff.diff(&held(), 13.0, t0());
        assert_eq!(rates(&actions), vec![0.95]);
        assert!(diff.slowing());
        assert!(diff.diff(&held(), 12.0, t0()).is_empty());
        let actions = diff.diff(&held(), 10.05, t0());
        assert_eq!(rates(&actions), vec![1.0]);
        assert!(!diff.slowing());
    }

    #[test]
    fn event_id_jump_seeks_and_resets_rate() {
        let mut diff = StateDiff::new();
        diff.diff(&held(), 0.0, t0());
        diff.diff(&held(), 13.0, t0()); // slowing latched
        let actions = diff.diff(&state(1, "held", 90.0, 1), 13.0, t0());
        assert_eq!(seeks(&actions), vec![90.0]);
        assert_eq!(rates(&actions), vec![1.0]);
        assert!(!diff.slowing());
        // No transport flip inside the event: none emitted.
        assert!(transports(&actions).is_empty());
    }

    #[test]
    fn transport_flip_within_an_event_seeks_and_sets_transport() {
        let mut diff = StateDiff::new();
        diff.diff(&held(), 10.0, t0());
        let actions = diff.diff(&state(0, "playing", 10.0, 1), 10.0, t0() + 1_000);
        assert_eq!(rates(&actions), vec![1.0]);
        assert_eq!(transports(&actions), vec![true]);
        // Server position extrapolated 1 s while playing.
        assert_eq!(seeks(&actions), vec![11.0]);
    }

    #[test]
    fn media_swap_seeks_zero_and_pauses() {
        let mut diff = StateDiff::new();
        diff.diff(&state(0, "playing", 10.0, 1), 10.0, t0());
        let actions = diff.diff(&state(2, "held", 0.0, 2), 50.0, t0());
        assert_eq!(
            actions,
            vec![
                PlayerAction::Seek(0.0),
                PlayerAction::Transport { playing: false },
                PlayerAction::Rate(1.0),
            ]
        );
    }

    fn playing(event_id: i64, position: f64) -> StateBroadcast {
        state(event_id, "playing", position, 1)
    }

    #[test]
    fn fresh_big_drift_is_swallowed_then_seeks_after_the_window() {
        let mut diff = StateDiff::new();
        diff.diff(&playing(5, 100.0), 100.0, t0());
        // A user scrub must not be yanked back before the detector runs.
        assert!(seeks(&diff.diff(&playing(5, 100.0), 120.0, t0())).is_empty());
        let actions = diff.diff(
            &playing(5, 100.0),
            120.0,
            t0() + StateDiff::DEBOUNCE_WINDOW_MS + 100,
        );
        // Extrapolated: 100 + 2.1.
        assert_eq!(seeks(&actions).len(), 1);
        assert!((seeks(&actions)[0] - 102.1).abs() < 1e-9);
    }

    #[test]
    fn new_event_seeks_immediately_echo_of_promoted_seek() {
        let mut diff = StateDiff::new();
        diff.diff(&playing(5, 100.0), 100.0, t0());
        diff.diff(&playing(5, 100.0), 120.0, t0());
        let actions = diff.diff(&playing(6, 120.0), 120.0, t0());
        assert_eq!(seeks(&actions), vec![120.0]);
    }

    #[test]
    fn held_transport_debounces_the_same_way() {
        let mut diff = StateDiff::new();
        diff.diff(&held(), 10.0, t0());
        assert!(seeks(&diff.diff(&held(), 60.0, t0())).is_empty());
        let actions = diff.diff(&held(), 60.0, t0() + StateDiff::DEBOUNCE_WINDOW_MS + 100);
        assert_eq!(seeks(&actions), vec![10.0]);
    }

    #[test]
    fn finished_near_player_plays_out_far_player_pauses_no_seeks() {
        let end = state(2, "finished", 120.0, 1);
        let mut near = StateDiff::new();
        near.diff(&state(1, "playing", 100.0, 1), 100.0, t0());
        let actions = near.diff(&end, 119.4, t0());
        assert!(seeks(&actions).is_empty());
        assert!(transports(&actions).is_empty());
        assert_eq!(rates(&actions), vec![1.0]);

        let mut far = StateDiff::new();
        far.diff(&state(1, "playing", 100.0, 1), 100.0, t0());
        let actions = far.diff(&end, 110.0, t0());
        assert!(seeks(&actions).is_empty());
        assert_eq!(transports(&actions), vec![false]);
        // Unchanged finished broadcast later: nothing, however far off.
        assert!(far.diff(&end, 50.0, t0() + 10_000).is_empty());
    }

    #[test]
    fn late_joiner_at_finished_lands_just_before_the_end_paused() {
        let mut diff = StateDiff::new();
        let actions = diff.diff(&state(5, "finished", 120.0, 1), 0.0, t0());
        assert_eq!(seeks(&actions), vec![119.0]);
        assert_eq!(transports(&actions), vec![false]);
    }

    #[test]
    fn seek_after_finished_goes_through_the_event_branch() {
        let mut diff = StateDiff::new();
        diff.diff(&state(5, "finished", 120.0, 1), 119.0, t0());
        // A seek turns finished into held at the new position (new event).
        let actions = diff.diff(&state(6, "held", 30.0, 1), 119.0, t0());
        assert_eq!(seeks(&actions), vec![30.0]);
        assert_eq!(rates(&actions), vec![1.0]);
        assert_eq!(transports(&actions), vec![false]);
    }

    #[test]
    fn server_position_at_extrapolates_on_the_server_clock() {
        // Dart: position 10 stamped 12:00:00, asked at 12:00:02.500 -> 12.5.
        let st = playing(1, 10.0);
        assert_eq!(server_position_at(&st, t0() + 2_500), 12.5);
        // Held/finished never extrapolate, however much time passes.
        assert_eq!(server_position_at(&held(), t0() + 60_000), 10.0);
        let fin = state(1, "finished", 10.0, 1);
        assert_eq!(server_position_at(&fin, t0() + 60_000), 10.0);
    }

    #[test]
    fn local_play_gate_matches_the_dart_table() {
        let member = |id: &str, presence: &str| Member {
            id: id.to_string(),
            presence: presence.to_string(),
            ..Member::default()
        };
        let mut st = playing(3, 10.0);
        st.members = vec![
            member("m1", "in"),
            member("m2", "brb"),
            member("m3", "out"),
            member("m4", "afk"),
        ];
        assert!(local_play_allowed(&st, "m1"));
        assert!(local_play_allowed(&st, "m2"));
        assert!(!local_play_allowed(&st, "m3"));
        assert!(!local_play_allowed(&st, "m4"));
        assert!(!local_play_allowed(&st, "nope"));
        assert!(!local_play_allowed(&st, ""));
    }

    #[test]
    fn reset_makes_the_next_broadcast_a_first_one() {
        let mut diff = StateDiff::new();
        diff.diff(&held(), 0.0, t0());
        diff.diff(&held(), 13.0, t0());
        assert!(diff.slowing());
        diff.reset();
        assert!(!diff.slowing());
        let actions = diff.diff(&held(), 0.0, t0());
        assert_eq!(seeks(&actions), vec![10.0]);
    }

    #[test]
    fn seek_landed_uses_the_drift_threshold_inclusively() {
        assert!(seek_landed(15.0, 10.0));
        assert!(seek_landed(5.0, 10.0));
        assert!(!seek_landed(15.001, 10.0));
        assert!(!seek_landed(4.999, 10.0));
    }
}
