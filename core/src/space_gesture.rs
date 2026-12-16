//! The Space key as a gesture (Dart `session/space_gesture.dart`): a tap
//! plays or pauses, a hold is BRB; while anyone else is BRB a tap toggles
//! your own BRB and a long hold continues without them. Pure: fed
//! key-down, the time held and key-up; no timers, no clock of its own.
//! Times are milliseconds (Dart `Duration`s in µs; thresholds are whole
//! milliseconds there too).

use crate::presence::Presence;

/// The gesture's timings (Dart `SpaceTiming`, `space_gesture.dart:9-30`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SpaceTiming {
    /// Held this long from a plain play or pause: BRB.
    pub brb_hold_ms: i64,
    /// Held this long while someone else is BRB: continue without them.
    pub continue_hold_ms: i64,
    /// While someone else is BRB, a press shorter than this is a tap.
    pub tap_max_ms: i64,
    /// The hold's words replace the pill's line this long into a press.
    pub words_after_ms: i64,
}

impl Default for SpaceTiming {
    fn default() -> Self {
        Self {
            brb_hold_ms: 600,
            continue_hold_ms: 2_000,
            tap_max_ms: 300,
            words_after_ms: 150,
        }
    }
}

/// What a Space gesture does to the group (Dart `SpaceAction`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpaceAction {
    /// Plain, the group wants to play: on key-down.
    Pause,
    /// Plain, paused: a tap (on key-up).
    Play,
    /// Plain: held to `brb_hold`; the group wanted to play at key-down.
    BrbKeepPlay,
    /// Plain: held to `brb_hold`; the group was paused at key-down.
    BrbKeepPause,
    /// You were BRB with nobody else, AFK or out: on key-down. Someone
    /// else is BRB and you are too: a tap.
    Back,
    /// Someone else is BRB: a tap makes you BRB too.
    BrbToo,
    /// Someone else is BRB: held to `continue_hold`.
    ContinueWithout,
}

/// Which hold is running (Dart `HoldKind`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HoldKind {
    Brb,
    ContinueWithout,
}

/// A hold in progress, for the pill: `progress` 0..1 of its time.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct HoldView {
    pub kind: HoldKind,
    pub progress: f64,
    pub held_ms: i64,
    /// Plain: the group wanted to play at key-down.
    pub was_playing: bool,
    /// While someone is BRB: letting go now still counts as a tap.
    pub tap_still: bool,
    /// You were BRB at key-down (the tap brings you back).
    pub self_brb: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    Plain,
    SomeoneBrb,
    Done,
}

#[derive(Debug, Clone, Copy)]
struct Press {
    mode: Mode,
    was_playing: bool,
    self_brb: bool,
    held_ms: i64,
}

/// The Space key's state machine (Dart `SpaceGesture`). Key repeats are
/// not fed (the caller drops them); a second key-down without an up is
/// ignored.
#[derive(Debug, Clone)]
pub struct SpaceGesture {
    pub timing: SpaceTiming,
    press: Option<Press>,
}

impl Default for SpaceGesture {
    fn default() -> Self {
        Self::new()
    }
}

impl SpaceGesture {
    pub fn new() -> Self {
        Self {
            timing: SpaceTiming::default(),
            press: None,
        }
    }

    pub fn down(&self) -> bool {
        self.press.is_some()
    }

    /// `self_presence`: where you stand; `others_brb`: someone else is
    /// BRB; `playing`: the group wants to play.
    pub fn key_down(
        &mut self,
        self_presence: Presence,
        others_brb: bool,
        playing: bool,
    ) -> Vec<SpaceAction> {
        if self.press.is_some() {
            return Vec::new();
        }
        if others_brb {
            self.press = Some(Press {
                mode: Mode::SomeoneBrb,
                was_playing: playing,
                self_brb: self_presence == Presence::Brb,
                held_ms: 0,
            });
            return Vec::new();
        }
        if self_presence != Presence::In {
            self.press = Some(Press {
                mode: Mode::Done,
                was_playing: playing,
                self_brb: false,
                held_ms: 0,
            });
            return vec![SpaceAction::Back];
        }
        self.press = Some(Press {
            mode: Mode::Plain,
            was_playing: playing,
            self_brb: false,
            held_ms: 0,
        });
        if playing {
            vec![SpaceAction::Pause]
        } else {
            Vec::new()
        }
    }

    /// The key is still down after `held_ms`: may finish a hold.
    pub fn tick(&mut self, held_ms: i64) -> Vec<SpaceAction> {
        let Some(p) = self.press.as_mut() else {
            return Vec::new();
        };
        p.held_ms = held_ms;
        match p.mode {
            Mode::Plain if held_ms >= self.timing.brb_hold_ms => {
                p.mode = Mode::Done;
                vec![if p.was_playing {
                    SpaceAction::BrbKeepPlay
                } else {
                    SpaceAction::BrbKeepPause
                }]
            }
            Mode::SomeoneBrb if held_ms >= self.timing.continue_hold_ms => {
                p.mode = Mode::Done;
                vec![SpaceAction::ContinueWithout]
            }
            _ => Vec::new(),
        }
    }

    /// The key went up after `held_ms`.
    pub fn key_up(&mut self, held_ms: i64) -> Vec<SpaceAction> {
        let out = self.tick(held_ms);
        if !out.is_empty() {
            self.press = None;
            return out;
        }
        let Some(p) = self.press.take() else {
            return Vec::new();
        };
        match p.mode {
            Mode::Plain => {
                if p.was_playing {
                    Vec::new()
                } else {
                    vec![SpaceAction::Play]
                }
            }
            Mode::SomeoneBrb if held_ms < self.timing.tap_max_ms => {
                vec![if p.self_brb {
                    SpaceAction::Back
                } else {
                    SpaceAction::BrbToo
                }]
            }
            _ => Vec::new(),
        }
    }

    /// The window lost the keys mid-press: the press is dropped.
    pub fn cancel(&mut self) {
        self.press = None;
    }

    /// The hold in progress, or `None` (none, or already done).
    pub fn hold(&self) -> Option<HoldView> {
        let p = self.press?;
        let of = |total: i64| -> f64 {
            if total <= 0 {
                1.0
            } else {
                (p.held_ms as f64 / total as f64).clamp(0.0, 1.0)
            }
        };
        match p.mode {
            Mode::Plain => Some(HoldView {
                kind: HoldKind::Brb,
                progress: of(self.timing.brb_hold_ms),
                held_ms: p.held_ms,
                was_playing: p.was_playing,
                tap_still: false,
                self_brb: false,
            }),
            Mode::SomeoneBrb => Some(HoldView {
                kind: HoldKind::ContinueWithout,
                progress: of(self.timing.continue_hold_ms),
                held_ms: p.held_ms,
                was_playing: false,
                tap_still: p.held_ms < self.timing.tap_max_ms,
                self_brb: p.self_brb,
            }),
            Mode::Done => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_playing_pauses_on_keydown_and_hold_is_brb_keep_play() {
        let mut g = SpaceGesture::new();
        assert_eq!(
            g.key_down(Presence::In, false, true),
            vec![SpaceAction::Pause]
        );
        assert!(g.tick(599).is_empty());
        assert_eq!(g.tick(600), vec![SpaceAction::BrbKeepPlay]);
        // Letting go after the hold does nothing more.
        assert!(g.key_up(700).is_empty());
        assert!(!g.down());
    }

    #[test]
    fn plain_paused_tap_plays_on_keyup_and_hold_is_brb_keep_pause() {
        let mut g = SpaceGesture::new();
        assert!(g.key_down(Presence::In, false, false).is_empty());
        assert_eq!(g.key_up(120), vec![SpaceAction::Play]);

        let mut g = SpaceGesture::new();
        g.key_down(Presence::In, false, false);
        assert_eq!(g.key_up(600), vec![SpaceAction::BrbKeepPause]);
    }

    #[test]
    fn plain_playing_tap_stays_paused_on_keyup() {
        let mut g = SpaceGesture::new();
        g.key_down(Presence::In, false, true);
        assert!(g.key_up(100).is_empty());
    }

    #[test]
    fn self_brb_or_out_goes_back_on_keydown() {
        for presence in [Presence::Brb, Presence::Afk, Presence::Out] {
            let mut g = SpaceGesture::new();
            assert_eq!(
                g.key_down(presence, false, true),
                vec![SpaceAction::Back],
                "{presence}"
            );
            assert!(g.key_up(50).is_empty());
        }
    }

    #[test]
    fn others_brb_tap_toggles_and_long_hold_continues_without() {
        // Tap while watching: BRB too.
        let mut g = SpaceGesture::new();
        assert!(g.key_down(Presence::In, true, true).is_empty());
        assert_eq!(g.key_up(200), vec![SpaceAction::BrbToo]);
        // Tap while self BRB: back.
        let mut g = SpaceGesture::new();
        g.key_down(Presence::Brb, true, true);
        assert_eq!(g.key_up(200), vec![SpaceAction::Back]);
        // Between tapMax and continueHold, letting go does nothing.
        let mut g = SpaceGesture::new();
        g.key_down(Presence::In, true, true);
        assert!(g.key_up(800).is_empty());
        // Held to continueHold: continue without them (even on key-up).
        let mut g = SpaceGesture::new();
        g.key_down(Presence::In, true, true);
        assert_eq!(g.key_up(2_000), vec![SpaceAction::ContinueWithout]);
    }

    #[test]
    fn second_keydown_ignored_cancel_drops_and_hold_reports_progress() {
        let mut g = SpaceGesture::new();
        g.key_down(Presence::In, false, true);
        assert!(g.key_down(Presence::In, false, false).is_empty());
        g.tick(300);
        let hold = g.hold().expect("hold");
        assert_eq!(hold.kind, HoldKind::Brb);
        assert_eq!(hold.progress, 0.5);
        assert!(hold.was_playing);
        g.cancel();
        assert!(!g.down());
        assert!(g.key_up(700).is_empty());
    }
}
