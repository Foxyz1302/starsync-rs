//! The stacked toast store (Dart `ToastItem` + `PartyToasts._shown`):
//! every notice that pops up stays here until its own lifetime runs
//! out — the view shows the newest six, oldest first, newest at the
//! bottom (toasts.dart:161). The leaf-ui one-at-a-time pill this
//! replaces dropped each toast the moment the next arrived; policy
//! (which notices toast, sounds, lifetimes — 5 s default, screenshots
//! 8 s) stays in `notify.rs`, this is only the store.


use crate::state::screenshots::{Shot, ShotOverlayState};
use crate::state::State;

/// What a click on a toast does (Dart `ToastItem.onTap`).
#[derive(Clone)]
pub(crate) enum ToastAction {
    /// A screenshot's: the same frame again, to crop it another way
    /// or switch the subtitles (app_shell.dart `_editShot`).
    EditShot(Shot),
}

/// One toast (Dart `ToastItem` + the shell's `ShellToast` split):
/// [text] is the whole notice as the notifier built it ("Bob: hi",
/// "Bob joined"); the view splits off [actor] for the sender line.
#[derive(Clone)]
pub(crate) struct ToastItem {
    /// Monotonic identity (Dart `ToastItem.id`), also the view key.
    pub seq: u64,
    seek: Option<(Option<i64>, f64)>,
    pub text: String,
    /// Who it is about (feed/chat toasts); `None` for the app's own.
    pub actor: Option<String>,
    /// The actor's member id when the notice carried one ('' when
    /// unknown: the view then resolves the avatar by name).
    pub actor_id: String,
    /// A chat message: a click opens the chat.
    pub chat: bool,
    /// A queue item's picture hash to show at the right ('' = none).
    pub thumb: String,
    /// Its own picture (a screenshot's thumb), decoded.
    pub picture: Option<rune::Image>,
    /// What a click on it does besides taking it away.
    pub action: Option<ToastAction>,
    pub shown_at: f64,
    pub duration: f64,
}

/// The plain-text toast lifetime (leaf-ui's `DEFAULT_TOAST_SECS`,
/// kept so direct `show_toast_at` callers do not change tempo).
pub(crate) const PLAIN_TOAST_SECS: f64 = leaf_ui::DEFAULT_TOAST_SECS;
/// The screenshot toast lifetime (Dart `ScreenshotTaken`'s 8 s —
/// long enough to click it for another crop).
pub(crate) const SCREENSHOT_TOAST_SECS: f64 = 8.0;
/// Toasts on screen at once (toasts.dart:161 `take(6)`).
pub(crate) const MAX_VISIBLE_TOASTS: usize = 6;

/// The stacked toasts plus the never-reset sequence counter (pill
/// keys stay unique across toasts and clears).
#[derive(Clone, Default)]
pub(crate) struct ToastStack {
    items: Vec<ToastItem>,
    seq: u64,
}

// `items`/`current`/`is_empty`/`clear`/`dismiss` are the test and
// host-side surface (the view reads `visible`); kept for parity with
// the one-at-a-time store they replace.
#[allow(dead_code)]
impl ToastStack {
    pub fn new() -> Self {
        Self::default()
    }

    /// Every toast still up, oldest first.
    pub fn items(&self) -> &[ToastItem] {
        &self.items
    }

    /// The newest toast (the old one-at-a-time `current`).
    pub fn current(&self) -> Option<&ToastItem> {
        self.items.last()
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    /// The newest `MAX_VISIBLE_TOASTS`, oldest first (newest last,
    /// at the bottom of the column).
    pub fn visible(&self) -> &[ToastItem] {
        let skip = self.items.len().saturating_sub(MAX_VISIBLE_TOASTS);
        &self.items[skip..]
    }

    /// The sequence of the most recent show (0 before the first).
    pub fn seq(&self) -> u64 {
        self.seq
    }

    fn push(&mut self, mut item: ToastItem) -> u64 {
        self.seq = self.seq.wrapping_add(1).max(1);
        item.seq = self.seq;
        self.items.push(item);
        self.seq
    }

    pub(crate) fn clear_seeks(&mut self) {
        self.items.retain(|item| item.seek.is_none());
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn show_seek(&mut self, id: String, name: String, media: Option<i64>, now: f64,
                           step: f64, live: bool, label: impl FnOnce(f64) -> String) -> bool {
        const LIFE: f64 = 3.5;
        let current = self.items.iter_mut().rev().find(|t| {
            t.actor_id == id && now < t.shown_at + LIFE && t.seek.is_some_and(|(m, _)| m == media)
        });
        let delta = step + current.as_ref().and_then(|t| t.seek).map_or(0., |(_, d)| d);
        if !live && delta.abs() < 2. {
            if let Some(item) = current {
                let seq = item.seq;
                self.dismiss(seq);
                return true;
            }
            return false;
        }
        let text = format!("{name} {}", label(delta));
        if let Some(item) = current {
            item.text = text;
            item.shown_at = now;
            item.seek = Some((media, delta));
        } else {
            self.show_notice(text, Some(name), id, false, String::new(), LIFE, now);
            self.items.last_mut().unwrap().seek = Some((media, delta));
        }
        true
    }

    /// A plain text toast (copied, errors, "Added …"): no actor,
    /// no picture, clicks pass through.
    pub fn show_text(&mut self, text: impl Into<String>, now: f64) -> u64 {
        self.push(ToastItem {
            seq: 0,
            seek: None,
            text: text.into(),
            actor: None,
            actor_id: String::new(),
            chat: false,
            thumb: String::new(),
            picture: None,
            action: None,
            shown_at: now,
            duration: PLAIN_TOAST_SECS,
        })
    }

    /// A notice through the policy: who it is about, chat-ness and
    /// the queue thumb it carries.
    #[allow(clippy::too_many_arguments)]
    pub fn show_notice(
        &mut self,
        text: impl Into<String>,
        actor: Option<String>,
        actor_id: String,
        chat: bool,
        thumb: String,
        duration: f64,
        now: f64,
    ) -> u64 {
        self.push(ToastItem {
            seq: 0,
            seek: None,
            text: text.into(),
            actor,
            actor_id,
            chat,
            thumb,
            picture: None,
            action: None,
            shown_at: now,
            duration,
        })
    }

    /// A screenshot's toast: its picture and its edit action.
    pub fn show_screenshot(
        &mut self,
        text: impl Into<String>,
        now: f64,
        picture: Option<rune::Image>,
        shot: Shot,
    ) -> u64 {
        self.push(ToastItem {
            seq: 0,
            seek: None,
            text: text.into(),
            actor: None,
            actor_id: String::new(),
            chat: false,
            thumb: String::new(),
            picture,
            action: Some(ToastAction::EditShot(shot)),
            shown_at: now,
            duration: SCREENSHOT_TOAST_SECS,
        })
    }

    /// Drop every toast (the sequence persists).
    pub fn clear(&mut self) {
        self.items.clear();
    }

    /// Take one toast down (a click took it).
    pub fn dismiss(&mut self, seq: u64) {
        self.items.retain(|t| t.seq != seq);
    }

    /// Remove and return one toast (a click runs its action).
    pub fn take(&mut self, seq: u64) -> Option<ToastItem> {
        let pos = self.items.iter().position(|t| t.seq == seq)?;
        Some(self.items.remove(pos))
    }

    /// Expire the toasts whose lifetime ran out on the caller's
    /// clock; the soonest remaining expiry paces the wake.
    pub fn poll(&mut self, now: f64) -> (bool, Option<f64>) {
        let before = self.items.len();
        self.items.retain(|t| now < t.shown_at + t.duration);
        let next = self.items.iter()
            .map(|t| t.shown_at + t.duration - now)
            .filter(|left| left.is_finite())
            .min_by(f64::total_cmp);
        (before != self.items.len(), next)
    }
}

impl State {
    /// A click on a toast (Dart `PartyToasts._open`): its own action
    /// runs (a screenshot's: edit it), else a chat toast opens the
    /// chat; either way the toast comes down.
    pub(crate) fn activate_toast(&mut self, seq: u64) {
        let Some(item) = self.toasts.take(seq) else {
            return;
        };
        match item.action {
            Some(ToastAction::EditShot(shot)) => {
                if self.shot.is_none() {
                    self.shot_preview = None;
                    self.shot = Some(ShotOverlayState::new(shot));
                }
            }
            None if item.chat => {
                // Dart: `if (!_chatOpen) _toggleChat()`; the panel
                // only exists inside a session here.
                if self.sync.is_some() && !self.chat_open {
                    self.toggle_chat();
                }
            }
            None => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shot() -> Shot {
        Shot {
            clean: crate::state::screenshots::FrameData { width: 1, height: 1, rgba: vec![0, 0, 0, 255].into() },
            subs: None,
            name: "x".to_owned(),
        }
    }

    #[test]
    fn stack_keeps_order_caps_view_at_six_and_expires_each() {
        let mut toasts = ToastStack::new();
        assert_eq!(toasts.seq(), 0);
        assert_eq!(toasts.poll(0.0), (false, None));
        for i in 0..8 {
            toasts.show_text(format!("t{i}"), 10.0 + i as f64);
        }
        assert_eq!(toasts.items().len(), 8, "nothing replaces anything any more");
        assert_eq!(toasts.current().map(|t| t.text.as_str()), Some("t7"), "current is the newest");
        let visible: Vec<&str> = toasts.visible().iter().map(|t| t.text.as_str()).collect();
        assert_eq!(visible, ["t2", "t3", "t4", "t5", "t6", "t7"], "newest six, oldest first");
        // t0 (10.0 + 1.8) is gone at 12.0; t1 (11.0 + 1.8) is not.
        let (expired, next) = toasts.poll(12.0);
        assert!(expired);
        assert!((next.unwrap() - 0.8).abs() < 1e-9);
        assert_eq!(toasts.current().map(|t| t.text.as_str()), Some("t7"));
        assert_eq!(toasts.items().len(), 7);
        assert_eq!(toasts.poll(20.0), (true, None));
        assert!(toasts.is_empty());
        assert_eq!(toasts.poll(21.0), (false, None));
        assert!(toasts.seq() >= 8, "the sequence persists across expiry");
        // Clear drops all; seq still persists; dismiss takes one.
        toasts.show_text("a", 30.0);
        let b = toasts.show_text("b", 30.0);
        toasts.dismiss(b);
        assert_eq!(toasts.current().map(|t| t.text.as_str()), Some("a"));
        let seq = toasts.seq();
        toasts.clear();
        assert!(toasts.is_empty() && toasts.seq() == seq);
    }

    #[test]
    fn notice_and_screenshot_toasts_carry_their_payloads() {
        let mut toasts = ToastStack::new();
        toasts.show_notice(
            "Bob: hi",
            Some("Bob".to_owned()),
            "m2".to_owned(),
            true,
            "thumb1".to_owned(),
            5.0,
            0.0,
        );
        let t = toasts.current().expect("notice toast");
        assert_eq!(t.actor.as_deref(), Some("Bob"));
        assert_eq!(t.actor_id, "m2");
        assert!(t.chat);
        assert_eq!(t.thumb, "thumb1");
        assert_eq!(t.duration, 5.0);

        toasts.show_screenshot("Saved and copied", 1.0, None, shot());
        let t = toasts.current().expect("screenshot toast");
        assert!(t.actor.is_none() && !t.chat);
        assert_eq!(t.duration, SCREENSHOT_TOAST_SECS);
        assert!(matches!(t.action, Some(ToastAction::EditShot(_))));
    }
}
