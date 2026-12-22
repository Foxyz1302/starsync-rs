//! The user-seek gate (`UserSeekGate` in Dart
//! `apps/desktop/lib/src/sync/user_seek.dart`, lines 1-88): turns a
//! burst of user seeks (seek-bar drag, arrow keys) into one `seek`
//! intent after 300 ms of quiet (`seekDebounceMs`), and tells the
//! caller when server seeks must not touch the player — while the
//! user is still seeking, while our sent seek has no echo yet (3 s
//! cap), and for the echo of our own seek.
//!
//! Also ported here, because they are pure and belong to the same
//! flow (they live in the coordinator, cited per item):
//!
//! - [`SeekRetry`] — re-apply a server seek once if it has not landed
//!   after 1.5 s (`_checkSeekLanded`, `session_coordinator.dart:1235-1261`,
//!   armed at `:877-881`); the coordinator supplies the recomputed
//!   target, the current event, the gate hold and relay-source state.
//! - [`flush_position`] — send where the player is now when it is
//!   playing within 2 s of the settled request (`_flushUserSeek`,
//!   `session_coordinator.dart:1281-1293`).
//!
//! Left in the coordinator (not pure): the seek-bar/key plumbing and
//! the immediate player move (`_userSeek`, `:1266-1279`), the debounce
//! timer, stripping seek actions from a diff (`:870-876` — the caller
//! applies [`UserSeekGate::holds_player`]/[`UserSeekGate::is_own_echo`]
//! exactly as there), and `playback.apply` / `connection.sendSeek`.
//!
//! All times are injected epoch milliseconds.

use crate::constants::SEEK_DEBOUNCE_MS;
use crate::protocol::StateBroadcast;
use crate::state_diff::seek_landed;

/// How long a server seek may take to land before it is re-applied
/// once (`_checkSeekLanded`, `session_coordinator.dart:1248`).
pub const SEEK_RETRY_AFTER_MS: i64 = 1_500;

/// The settled seek to send (Dart's `({double position, int seq})?`
/// record, `user_seek.dart:40`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SettledSeek {
    pub position: f64,
    pub seq: i64,
}

/// Turns user-seek bursts into settled intents and owns the
/// hold/echo state (Dart `UserSeekGate`, `user_seek.dart:11-88`).
/// Defaults mirror Dart: debounce `seekDebounceMs` (300 ms), echo
/// timeout 3 s (`user_seek.dart:15-18`).
#[derive(Debug, Clone)]
pub struct UserSeekGate {
    debounce_ms: i64,
    echo_timeout_ms: i64,
    target: Option<f64>,
    requested_at_ms: Option<i64>,
    seq: i64,
    sent_seq: i64,
    sent_at_ms: Option<i64>,
}

impl Default for UserSeekGate {
    fn default() -> Self {
        Self::new()
    }
}

impl UserSeekGate {
    pub fn new() -> Self {
        Self::with_durations(SEEK_DEBOUNCE_MS, 3_000)
    }

    /// Dart's named parameters: `UserSeekGate({debounce, echoTimeout})`.
    pub fn with_durations(debounce_ms: i64, echo_timeout_ms: i64) -> Self {
        Self {
            debounce_ms,
            echo_timeout_ms,
            target: None,
            requested_at_ms: None,
            seq: 0,
            sent_seq: 0,
            sent_at_ms: None,
        }
    }

    pub fn debounce_ms(&self) -> i64 {
        self.debounce_ms
    }

    pub fn echo_timeout_ms(&self) -> i64 {
        self.echo_timeout_ms
    }

    /// Latest requested position, while a request or its echo is
    /// pending (Dart `target`, `user_seek.dart:27`).
    pub fn target(&self) -> Option<f64> {
        self.target
    }

    /// The seq of the last settled seek sent (0 before the first).
    pub fn sent_seq(&self) -> i64 {
        self.sent_seq
    }

    /// The user asked for [position] at [now_ms] (`user_seek.dart:30-33`).
    pub fn request(&mut self, position: f64, now_ms: i64) {
        self.target = Some(position);
        self.requested_at_ms = Some(now_ms);
    }

    /// Still within the debounce of the last request
    /// (`user_seek.dart:35-36`): `< debounce`.
    pub fn scrubbing(&self, now_ms: i64) -> bool {
        self.requested_at_ms
            .is_some_and(|requested| now_ms - requested < self.debounce_ms)
    }

    /// The settled request to send, once the debounce has passed
    /// since the last one; the returned `seq` is fresh (monotonic)
    /// and is what the server echoes in `state.seekSeq`
    /// (`user_seek.dart:40-47`). `None` while scrubbing or when
    /// nothing is pending; a settled request is sent only once.
    pub fn take_settled(&mut self, now_ms: i64) -> Option<SettledSeek> {
        let target = self.target?;
        if self.requested_at_ms.is_none() || self.scrubbing(now_ms) {
            return None;
        }
        self.requested_at_ms = None;
        self.seq += 1;
        self.sent_seq = self.seq;
        self.sent_at_ms = Some(now_ms);
        Some(SettledSeek {
            position: target,
            seq: self.sent_seq,
        })
    }

    fn awaiting_echo(&self) -> bool {
        self.sent_at_ms.is_some()
    }

    /// Server seeks are ignored while this holds
    /// (`user_seek.dart:52-62`): a request is unsent, or a sent seek
    /// has no echo yet. At `echo_timeout` the hold lapses and the
    /// pending target is dropped. Note Dart checks the pending
    /// request first: an unsent request holds indefinitely, however
    /// old it is.
    pub fn holds_player(&mut self, now_ms: i64) -> bool {
        if self.requested_at_ms.is_some() {
            return true;
        }
        let Some(sent_at) = self.sent_at_ms else {
            return false;
        };
        if now_ms - sent_at >= self.echo_timeout_ms {
            self.sent_at_ms = None;
            self.target = None;
            return false;
        }
        true
    }

    /// The state's current event is a seek this client sent
    /// (`user_seek.dart:65-72`): our member id, a positive seq this
    /// gate has issued.
    pub fn is_own_echo(&self, state: &StateBroadcast, member_id: &str) -> bool {
        let Some(seq) = state.seek_seq else {
            return false;
        };
        !member_id.is_empty() && state.seek_by.as_deref() == Some(member_id) && seq > 0 && seq <= self.seq
    }

    /// Feed every state: the echo of the last sent seek ends the
    /// hold (`user_seek.dart:75-81`). While a newer request is
    /// pending (unsent), echoes are not consumed.
    pub fn observe(&mut self, state: &StateBroadcast, member_id: &str) {
        if !self.awaiting_echo() || self.requested_at_ms.is_some() {
            return;
        }
        if self.is_own_echo(state, member_id)
            && state.seek_seq.is_some_and(|seq| seq >= self.sent_seq)
        {
            self.sent_at_ms = None;
            self.target = None;
        }
    }

    /// Forget the pending request/echo (Dart `reset`,
    /// `user_seek.dart:83-87`). As in Dart, the seq counter is *not*
    /// reset: seqs stay monotonic for the gate's life.
    pub fn reset(&mut self) {
        self.target = None;
        self.requested_at_ms = None;
        self.sent_at_ms = None;
    }
}

/// The position to actually send for a settled seek
/// (`_flushUserSeek`, `session_coordinator.dart:1285-1292`): the
/// player has played on since the request, so when it is playing and
/// within 2 s of the settled position, send where the player is now
/// (the server's clock and ours agree when the echo comes back);
/// otherwise the settled position. Strictly less than 2.0 s.
pub fn flush_position(settled_position: f64, own_position: f64, playing: bool) -> f64 {
    if playing && (own_position - settled_position).abs() < 2.0 {
        own_position
    } else {
        settled_position
    }
}

/// Re-apply a server seek once if it has not landed in 1.5 s
/// (`_checkSeekLanded`, `session_coordinator.dart:1235-1261`, armed
/// whenever an applied action list contains a seek, `:877-881`).
/// Pure: the caller feeds the current event id, whether the
/// user-seek gate holds the player, whether the relay source is
/// down, the player's own position and the server position
/// *recomputed now* — and applies the returned target if any.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SeekRetry {
    pending_event: Option<i64>,
    pending_at_ms: Option<i64>,
    retries: i64,
}

impl Default for SeekRetry {
    fn default() -> Self {
        Self::new()
    }
}

impl SeekRetry {
    pub fn new() -> Self {
        Self {
            pending_event: None,
            pending_at_ms: None,
            retries: 0,
        }
    }

    /// A seek for [event_id] was just applied at [now_ms]
    /// (`session_coordinator.dart:877-881`).
    pub fn note_applied_seek(&mut self, event_id: i64, now_ms: i64) {
        self.pending_event = Some(event_id);
        self.pending_at_ms = Some(now_ms);
        self.retries = 0;
    }

    pub fn clear(&mut self) {
        self.pending_event = None;
        self.pending_at_ms = None;
        self.retries = 0;
    }

    pub fn pending_event(&self) -> Option<i64> {
        self.pending_event
    }

    /// The heartbeat check (`session_coordinator.dart:1238-1261`):
    /// `Some(target)` to seek to once. Dropped (and cleared) when a
    /// newer event, a user-seek hold or a down relay source took
    /// over; waits `SEEK_RETRY_AFTER_MS`; clears when the seek has
    /// landed ([`seek_landed`]); retries exactly once, then clears.
    pub fn check(
        &mut self,
        now_ms: i64,
        current_event_id: i64,
        holds_player: bool,
        source_down: bool,
        own_position: f64,
        server_position_now: f64,
    ) -> Option<f64> {
        self.check_with_position(
            now_ms, current_event_id, holds_player, source_down, || own_position, server_position_now,
        )
    }

    /// Sample the player only when a pending seek is due for verification.
    /// The coordinator can tick on every frame, and reading mpv is synchronous.
    pub fn check_with_position(
        &mut self,
        now_ms: i64,
        current_event_id: i64,
        holds_player: bool,
        source_down: bool,
        own_position: impl FnOnce() -> f64,
        server_position_now: f64,
    ) -> Option<f64> {
        let (Some(event), Some(at)) = (self.pending_event, self.pending_at_ms) else {
            return None;
        };
        if event != current_event_id || holds_player || source_down {
            self.clear();
            return None;
        }
        if now_ms - at < SEEK_RETRY_AFTER_MS {
            return None;
        }
        if seek_landed(own_position(), server_position_now) {
            self.clear();
            return None;
        }
        if self.retries < 1 {
            self.retries += 1;
            self.pending_at_ms = Some(now_ms);
            Some(server_position_now)
        } else {
            self.clear();
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state(seek_by: Option<&str>, seek_seq: Option<i64>) -> StateBroadcast {
        StateBroadcast {
            event_id: 1,
            transport: "playing".to_string(),
            seek_by: seek_by.map(str::to_string),
            seek_seq,
            ..StateBroadcast::default()
        }
    }

    // Dart `user_seek_test.dart`, with the fake clock in ms.

    #[test]
    fn a_drag_is_one_seek_sent_after_the_user_stops() {
        let mut gate = UserSeekGate::with_durations(300, 3_000);
        for i in 0..100 {
            let now = i * 30;
            gate.request(20.0 + i as f64, now);
            assert_eq!(gate.take_settled(now + 10), None, "still dragging at {i}");
            assert!(gate.holds_player(now + 10));
        }
        let sent = gate.take_settled(99 * 30 + 300).expect("settled");
        assert_eq!(sent.position, 119.0);
        assert_eq!(sent.seq, 1);
        assert_eq!(gate.take_settled(99 * 30 + 600), None, "sent once");
    }

    #[test]
    fn holds_until_the_echo_of_the_last_seek_then_releases() {
        let mut gate = UserSeekGate::with_durations(300, 3_000);
        gate.request(50.0, 0);
        let first = gate.take_settled(300).unwrap();
        gate.request(60.0, 400);
        let second = gate.take_settled(700).unwrap();
        assert_eq!(second.seq, first.seq + 1);
        // Echo of the older seek: ours, but the hold stays.
        let old = state(Some("m1"), Some(first.seq));
        assert!(gate.is_own_echo(&old, "m1"));
        gate.observe(&old, "m1");
        assert!(gate.holds_player(800));
        gate.observe(&state(Some("m1"), Some(second.seq)), "m1");
        assert!(!gate.holds_player(900));
        assert_eq!(gate.target(), None);
    }

    #[test]
    fn someone_elses_seek_is_not_ours() {
        let mut gate = UserSeekGate::new();
        gate.request(5.0, 0);
        gate.take_settled(1_000);
        assert!(!gate.is_own_echo(&state(Some("m2"), Some(1)), "m1"));
        assert!(!gate.is_own_echo(&state(None, None), "m1"));
        assert!(!gate.is_own_echo(&state(Some("m1"), Some(1)), ""));
        assert!(!gate.is_own_echo(&state(Some("m1"), Some(0)), "m1"));
        assert!(!gate.is_own_echo(&state(Some("m1"), Some(2)), "m1")); // seq not issued yet
    }

    #[test]
    fn a_lost_echo_stops_holding_after_the_timeout() {
        let mut gate = UserSeekGate::with_durations(300, 3_000);
        gate.request(5.0, 0);
        gate.take_settled(300);
        assert!(gate.holds_player(3_000));
        assert!(!gate.holds_player(3_400));
        assert_eq!(gate.target(), None);
    }

    #[test]
    fn debounce_boundary_is_strict_and_an_unsent_request_always_holds() {
        let mut gate = UserSeekGate::with_durations(300, 3_000);
        gate.request(5.0, 1_000);
        assert!(gate.scrubbing(1_299));
        assert!(!gate.scrubbing(1_300)); // Dart: `< debounce`
        // Never settled: holds forever (the coordinator's timer settles it).
        assert!(gate.holds_player(999_999));
        assert_eq!(gate.take_settled(1_300).unwrap().position, 5.0);
    }

    #[test]
    fn seq_is_monotonic_across_reset_as_in_dart() {
        let mut gate = UserSeekGate::new();
        gate.request(5.0, 0);
        assert_eq!(gate.take_settled(300).unwrap().seq, 1);
        gate.reset();
        assert_eq!(gate.target(), None);
        assert!(!gate.holds_player(301));
        gate.request(6.0, 400);
        assert_eq!(gate.take_settled(700).unwrap().seq, 2);
    }

    #[test]
    fn observe_does_not_consume_an_echo_while_a_request_is_pending() {
        let mut gate = UserSeekGate::new();
        gate.request(5.0, 0);
        let sent = gate.take_settled(300).unwrap();
        gate.request(9.0, 400); // unsent newer request
        gate.observe(&state(Some("m1"), Some(sent.seq)), "m1");
        // Still holding (the new request holds); target kept.
        assert!(gate.holds_player(500));
        assert_eq!(gate.target(), Some(9.0));
    }

    #[test]
    fn flush_position_sends_the_players_now_position_when_playing_close() {
        assert_eq!(flush_position(50.0, 51.9, true), 51.9);
        assert_eq!(flush_position(50.0, 48.1, true), 48.1);
        // Exactly 2 s away, or paused: the settled position keeps.
        assert_eq!(flush_position(50.0, 52.0, true), 50.0);
        assert_eq!(flush_position(50.0, 51.0, false), 50.0);
        assert_eq!(flush_position(50.0, 90.0, true), 50.0);
    }

    #[test]
    fn seek_retry_samples_only_when_due_and_still_valid() {
        let mut retry = SeekRetry::new();
        let unused = || panic!("unnecessary player read");
        assert_eq!(retry.check_with_position(0, 1, false, false, unused, 20.0), None);
        retry.note_applied_seek(1, 0);
        assert_eq!(retry.check_with_position(1499, 1, false, false, unused, 20.0), None);
        assert_eq!(retry.check_with_position(1500, 1, false, false, || 0.0, 20.0), Some(20.0));
        assert_eq!(retry.check_with_position(3000, 1, true, false, unused, 20.0), None);
        assert_eq!(retry.pending_event(), None);
    }

    #[test]
    fn seek_retry_reapplies_once_after_1500ms_to_the_now_target() {
        let mut retry = SeekRetry::new();
        retry.note_applied_seek(7, 10_000);
        // Too early.
        assert_eq!(retry.check(11_499, 7, false, false, 0.0, 100.0), None);
        // Not landed: re-apply to the recomputed target.
        assert_eq!(retry.check(11_500, 7, false, false, 0.0, 101.5), Some(101.5));
        // Once only: another 1.5 s with no landing clears it.
        assert_eq!(retry.check(13_000, 7, false, false, 0.0, 103.0), None);
        assert_eq!(retry.pending_event(), None);
    }

    #[test]
    fn seek_retry_clears_when_landed_newer_event_holds_or_source_down() {
        let mut retry = SeekRetry::new();
        // Landed within the threshold of the recomputed target.
        retry.note_applied_seek(7, 0);
        assert_eq!(retry.check(2_000, 7, false, false, 99.0, 100.0), None);
        assert_eq!(retry.pending_event(), None);
        // A newer event took over.
        retry.note_applied_seek(7, 0);
        assert_eq!(retry.check(2_000, 8, false, false, 0.0, 100.0), None);
        assert_eq!(retry.pending_event(), None);
        // The user is seeking: held off (and dropped, as in Dart).
        retry.note_applied_seek(7, 0);
        assert_eq!(retry.check(2_000, 7, true, false, 0.0, 100.0), None);
        assert_eq!(retry.pending_event(), None);
        // Relay source down: never asked again.
        retry.note_applied_seek(7, 0);
        assert_eq!(retry.check(2_000, 7, false, true, 0.0, 100.0), None);
        assert_eq!(retry.pending_event(), None);
    }
}
