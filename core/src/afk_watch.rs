//! AFK / minimised automatic sit-out (`afk_watch.dart`): no input
//! for 10 minutes while nothing plays sets this member AFK (never
//! during playback — watching counts as input — never on a BRB
//! member, never when alone); any input after a 1.2 s guard brings
//! it back. Minimised (or hidden) for 10 minutes while it plays
//! sets it Out (`minimised`); Space or Join brings that back, not
//! the window. Pure: the session feeds it input, window changes and
//! a 1 s tick; all times are caller-clock epoch ms.

use crate::presence::Presence;

/// No input for this long while nothing plays: AFK.
pub const AFK_IDLE_MS: i64 = 10 * 60 * 1000;
/// Minimised for this long while it plays: Out (`minimised`).
pub const AFK_MINIMISED_MS: i64 = 10 * 60 * 1000;
/// Input this soon after AFK began does not end it (the click or
/// key that happened to land with it).
pub const AFK_GUARD_MS: i64 = 1200;
/// A sent step waits this long for its echo in a state before it
/// may be sent again (Dart `_echoWait`).
const ECHO_WAIT_MS: i64 = 10_000;

/// Where the app window stands (Dart `WindowActivity`,
/// window_activity.dart): auto sit-out and the Notifier read it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum WindowActivity {
    /// The window has the keyboard focus.
    #[default]
    Focused,
    /// Shown, but another window has the focus.
    Unfocused,
    /// Minimised to the taskbar.
    Minimised,
    /// Hidden (closing, or a platform that hides instead).
    Hidden,
}

impl WindowActivity {
    /// Not in front of the user: notices go out as system
    /// notifications, and the window counts as background.
    pub fn background(&self) -> bool {
        *self != WindowActivity::Focused
    }
}

/// What [`AfkWatch::tick`] asks the session to do (Dart `AfkStep`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AfkStep {
    /// Nothing.
    #[default]
    Stay,
    /// Go AFK (presence `afk`).
    Afk,
    /// Go out, minimised while it played (presence `out`, `minimised`).
    OutMinimised,
    /// Back from AFK (presence `in`): any input after the guard.
    Back,
}

/// The AFK watch (Dart `AfkWatch`, afk_watch.dart:42-114).
#[derive(Debug, Clone, PartialEq)]
pub struct AfkWatch {
    idle_after_ms: i64,
    minimised_after_ms: i64,
    last_active_ms: i64,
    minimised_since_ms: Option<i64>,
    /// When this member was first seen AFK.
    afk_since_ms: Option<i64>,
    /// Input came after the guard since AFK began.
    input_since_afk: bool,
    /// A step sent, not yet seen in a state.
    sent: AfkStep,
    sent_at_ms: Option<i64>,
}

impl AfkWatch {
    pub fn new(now_ms: i64) -> Self {
        Self::with_durations(now_ms, AFK_IDLE_MS, AFK_MINIMISED_MS)
    }

    pub fn with_durations(now_ms: i64, idle_after_ms: i64, minimised_after_ms: i64) -> Self {
        Self {
            idle_after_ms,
            minimised_after_ms,
            last_active_ms: now_ms,
            minimised_since_ms: None,
            afk_since_ms: None,
            input_since_afk: false,
            sent: AfkStep::Stay,
            sent_at_ms: None,
        }
    }

    /// Keyboard, mouse or any action in the app.
    pub fn input(&mut self, now_ms: i64) {
        self.last_active_ms = now_ms;
        if let Some(since) = self.afk_since_ms {
            if now_ms - since >= AFK_GUARD_MS {
                self.input_since_afk = true;
            }
        }
    }

    /// The window's focus or visibility changed.
    pub fn window(&mut self, activity: WindowActivity, now_ms: i64) {
        match activity {
            WindowActivity::Minimised | WindowActivity::Hidden => {
                if self.minimised_since_ms.is_none() {
                    self.minimised_since_ms = Some(now_ms);
                }
            }
            WindowActivity::Focused => {
                self.minimised_since_ms = None;
                self.input(now_ms);
            }
            WindowActivity::Unfocused => {
                self.minimised_since_ms = None;
            }
        }
    }

    /// Once a second. `self_presence`: this member's standing in
    /// the latest state (`None`: not in one, disconnected or gone);
    /// `playing`: the group plays (`transport == "playing"`);
    /// `alone`: nobody else connected.
    pub fn tick(&mut self, now_ms: i64, self_presence: Option<Presence>, playing: bool, alone: bool) -> AfkStep {
        if playing {
            self.last_active_ms = now_ms;
        }
        if self_presence == Some(Presence::Afk) {
            if self.afk_since_ms.is_none() {
                self.afk_since_ms = Some(now_ms);
            }
            let sent_at = self.sent_at_ms;
            // The AFK sent came back; a back sent waits for its echo.
            if self.sent == AfkStep::Afk || sent_at.is_none() || now_ms - sent_at.unwrap_or(now_ms) >= ECHO_WAIT_MS {
                self.sent_at_ms = None;
            }
            if self.sent_at_ms.is_some() {
                return AfkStep::Stay;
            }
            if self.input_since_afk {
                self.input_since_afk = false;
                return self.send(AfkStep::Back, now_ms);
            }
            return AfkStep::Stay;
        }
        self.afk_since_ms = None;
        self.input_since_afk = false;
        if let Some(sent_at) = self.sent_at_ms {
            if now_ms - sent_at < ECHO_WAIT_MS {
                return AfkStep::Stay;
            }
        }
        self.sent_at_ms = None;
        if self_presence != Some(Presence::In) || alone {
            return AfkStep::Stay;
        }
        if playing {
            if let Some(since) = self.minimised_since_ms {
                if now_ms - since >= self.minimised_after_ms {
                    return self.send(AfkStep::OutMinimised, now_ms);
                }
            }
        }
        if !playing && now_ms - self.last_active_ms >= self.idle_after_ms {
            return self.send(AfkStep::Afk, now_ms);
        }
        AfkStep::Stay
    }

    fn send(&mut self, step: AfkStep, now_ms: i64) -> AfkStep {
        self.sent = step;
        self.sent_at_ms = Some(now_ms);
        step
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIN: i64 = 60_000;

    /// Idle out at exactly 10 min while nothing plays.
    #[test]
    fn idle_out_at_ten_minutes_while_nothing_plays() {
        let mut w = AfkWatch::new(0);
        assert_eq!(w.tick(10 * MIN - 1, Some(Presence::In), false, false), AfkStep::Stay);
        assert_eq!(w.tick(10 * MIN, Some(Presence::In), false, false), AfkStep::Afk);
    }

    /// Playing counts as activity: a pause after a long watch
    /// starts fresh.
    #[test]
    fn playing_counts_as_input() {
        let mut w = AfkWatch::new(0);
        // Plays for 30 minutes (ticked each second in spirit).
        assert_eq!(w.tick(30 * MIN, Some(Presence::In), true, false), AfkStep::Stay);
        assert_eq!(w.tick(39 * MIN, Some(Presence::In), false, false), AfkStep::Stay);
        assert_eq!(w.tick(40 * MIN, Some(Presence::In), false, false), AfkStep::Afk);
    }

    /// Input resets the idle clock.
    #[test]
    fn input_resets_the_idle_clock() {
        let mut w = AfkWatch::new(0);
        w.input(9 * MIN);
        assert_eq!(w.tick(18 * MIN, Some(Presence::In), false, false), AfkStep::Stay);
        assert_eq!(w.tick(19 * MIN, Some(Presence::In), false, false), AfkStep::Afk);
    }

    /// Never on a BRB member, never alone, never when not `in`,
    /// never without a standing.
    #[test]
    fn never_brb_alone_or_standing_elsewhere() {
        for (presence, alone) in [
            (Some(Presence::Brb), false),
            (Some(Presence::Out), false),
            (Some(Presence::In), true),
            (None, false),
        ] {
            let mut w = AfkWatch::new(0);
            assert_eq!(
                w.tick(60 * MIN, presence, false, alone),
                AfkStep::Stay,
                "{presence:?} alone={alone} must never AFK out"
            );
        }
    }

    /// Back from AFK: input inside the 1.2 s guard does not count;
    /// input after it does, and the echo of the AFK send (or a back
    /// already sent) holds further steps.
    #[test]
    fn back_from_afk_needs_input_after_the_guard() {
        let mut w = AfkWatch::new(0);
        assert_eq!(w.tick(10 * MIN, Some(Presence::In), false, false), AfkStep::Afk);
        // The state now says AFK.
        w.input(10 * MIN + 2_000);
        // Still inside the echo wait of the sent AFK? No: the AFK
        // step came back (self is afk), so the send is consumed —
        // but the input landed 2 s after the send, and first-seen
        // AFK is now: the guard runs from first-seen.
        assert_eq!(w.tick(10 * MIN + 2_000, Some(Presence::Afk), false, false), AfkStep::Stay);
        w.input(10 * MIN + 2_000 + AFK_GUARD_MS);
        assert_eq!(
            w.tick(10 * MIN + 2_000 + AFK_GUARD_MS, Some(Presence::Afk), false, false),
            AfkStep::Back
        );
        // Back sent but not echoed: more input does not re-send.
        w.input(10 * MIN + 2_000 + AFK_GUARD_MS + 5_000);
        assert_eq!(
            w.tick(10 * MIN + 2_000 + AFK_GUARD_MS + 5_000, Some(Presence::Afk), false, false),
            AfkStep::Stay
        );
    }

    /// Input inside the guard window after first-seen AFK does not
    /// bring the member back.
    #[test]
    fn input_inside_the_guard_does_not_end_afk() {
        let mut w = AfkWatch::new(0);
        assert_eq!(w.tick(10 * MIN, Some(Presence::Afk), false, false), AfkStep::Stay);
        w.input(10 * MIN + AFK_GUARD_MS - 1);
        assert_eq!(w.tick(10 * MIN + 30_000, Some(Presence::Afk), false, false), AfkStep::Stay);
    }

    /// Minimised while playing: out at 10 min; focus clears it
    /// (and counts as input); blur clears the timer too (Dart).
    #[test]
    fn minimised_out_only_while_playing() {
        let mut w = AfkWatch::new(0);
        w.window(WindowActivity::Minimised, 0);
        assert_eq!(w.tick(10 * MIN - 1, Some(Presence::In), true, false), AfkStep::Stay);
        assert_eq!(w.tick(10 * MIN, Some(Presence::In), true, false), AfkStep::OutMinimised);

        // Focused clears the minimised clock.
        let mut w = AfkWatch::new(0);
        w.window(WindowActivity::Minimised, 0);
        w.window(WindowActivity::Focused, 5 * MIN);
        assert_eq!(w.tick(20 * MIN, Some(Presence::In), true, false), AfkStep::Stay);

        // Unfocused (blur, or a restore) clears it as well.
        let mut w = AfkWatch::new(0);
        w.window(WindowActivity::Hidden, 0);
        w.window(WindowActivity::Unfocused, 5 * MIN);
        assert_eq!(w.tick(20 * MIN, Some(Presence::In), true, false), AfkStep::Stay);

        // Minimised while nothing plays never goes out-minimised
        // (it goes AFK through the idle path instead).
        let mut w = AfkWatch::new(0);
        w.window(WindowActivity::Minimised, 0);
        assert_eq!(w.tick(10 * MIN, Some(Presence::In), false, false), AfkStep::Afk);
    }

    /// A sent step is not re-sent inside its 10 s echo window,
    /// even when the state has not caught up yet.
    #[test]
    fn sent_steps_wait_for_their_echo() {
        let mut w = AfkWatch::new(0);
        assert_eq!(w.tick(10 * MIN, Some(Presence::In), false, false), AfkStep::Afk);
        // State still says `in` (no echo): no re-send within 10 s.
        assert_eq!(w.tick(10 * MIN + 1_000, Some(Presence::In), false, false), AfkStep::Stay);
        assert_eq!(w.tick(10 * MIN + 10_000, Some(Presence::In), false, false), AfkStep::Afk);
    }

    #[test]
    fn window_activity_background() {
        assert!(!WindowActivity::Focused.background());
        assert!(WindowActivity::Unfocused.background());
        assert!(WindowActivity::Minimised.background());
        assert!(WindowActivity::Hidden.background());
    }
}
