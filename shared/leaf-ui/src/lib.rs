//! Reusable Rune UI pieces, starting with the transient toast system.
//!
//! [`ToastState`] is the whole behaviour of a one-at-a-time toast: showing
//! replaces the current toast and bumps a sequence counter (so a repeated
//! show remounts the pill and replays its entrance), and a caller-supplied
//! clock (milliseconds or seconds — the caller's unit, passed to every
//! call) drives expiry. Nothing here knows about any app: a toast carries
//! plain text, an optional icon glyph and an optional caller-defined kind
//! `K` (e.g. a video-feedback flavour the app's view maps to icon/label).
//!
//! [`toast_pill`] renders a text toast as a handlerless pill `El` from a
//! Rune `tok::Theme`. The app owns positioning (where over its page the
//! pill floats) and the poll tick that expires it.

use rune::tok::{self, type_};
use rune::{Color, Curve, Easing, El, Family, TextStyle, Transition, el, row, text};

/// Default lifetime of a text toast, in the caller's clock units when the
/// caller polls in seconds (the unit the originating app used).
pub const DEFAULT_TOAST_SECS: f64 = 1.8;

/// One transient toast. `kind` is set for caller-typed toasts (text/icon
/// are then derived by the app's view); plain text toasts leave it `None`.
#[derive(Clone, Debug)]
pub struct Toast<K> {
    pub text: String,
    pub icon: Option<&'static str>,
    pub kind: Option<K>,
    pub shown_at: f64,
    pub duration: f64,
    pub seq: u64,
}

/// The outcome of one [`ToastState::poll`] at a caller-supplied instant.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ToastPoll {
    /// No toast is up; nothing to schedule.
    Idle,
    /// A toast is up with this much caller-clock time left before expiry.
    Pending(f64),
    /// The toast reached its expiry and was dropped (its sequence counter
    /// persists for the next pill's identity).
    Expired,
}

/// One-at-a-time toast state. Showing replaces; expiry is driven by the
/// caller's poll clock, passed into every call.
#[derive(Clone, Debug)]
pub struct ToastState<K> {
    current: Option<Toast<K>>,
    seq: u64,
}

impl<K> Default for ToastState<K> {
    fn default() -> Self {
        Self {
            current: None,
            seq: 0,
        }
    }
}

impl<K> ToastState<K> {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn current(&self) -> Option<&Toast<K>> {
        self.current.as_ref()
    }

    pub fn is_empty(&self) -> bool {
        self.current.is_none()
    }

    /// The sequence of the most recent show (0 before the first). Bumped
    /// per show and never reset, so pill keys stay unique across toasts.
    pub fn seq(&self) -> u64 {
        self.seq
    }

    /// Show a toast now (`now` in the caller's clock units), replacing any
    /// toast already up.
    pub fn show(
        &mut self,
        text: impl Into<String>,
        icon: Option<&'static str>,
        kind: Option<K>,
        duration: f64,
        now: f64,
    ) {
        self.seq = self.seq.wrapping_add(1).max(1);
        let seq = self.seq;
        self.current = Some(Toast {
            text: text.into(),
            icon,
            kind,
            shown_at: now,
            duration,
            seq,
        });
    }

    /// Show a plain text toast with the default duration.
    pub fn show_text(&mut self, text: impl Into<String>, now: f64) {
        self.show(text, None, None, DEFAULT_TOAST_SECS, now);
    }

    /// Drop the current toast.
    pub fn clear(&mut self) {
        self.current = None;
    }

    /// Drop the current toast only when it is a kind-carrying one (session
    /// resets and fresh views drop the feedback pill; a text toast
    /// survives them).
    pub fn clear_kind(&mut self) {
        if self.current.as_ref().is_some_and(|t| t.kind.is_some()) {
            self.current = None;
        }
    }

    /// Expire the toast on the caller's clock. The caller owns frame
    /// scheduling: on `Pending(remaining)` it wakes itself at expiry, on
    /// `Expired` it reports the change (and marks the commit animated, so
    /// the pill's exit fade plays instead of popping).
    pub fn poll(&mut self, now: f64) -> ToastPoll {
        let Some(toast) = &self.current else {
            return ToastPoll::Idle;
        };
        let expiry = toast.shown_at + toast.duration;
        if now >= expiry {
            self.current = None;
            ToastPoll::Expired
        } else {
            ToastPoll::Pending(expiry - now)
        }
    }
}

/// Render a text toast pill at (`rel_x`, `rel_y`) in a `rel_w`-wide row
/// (relative to the parent's padding box, like Rune's `absolute`).
/// Handlerless and `a11y_hidden`: the toast never intercepts presses.
/// The caller decides which toasts render as text pills; this builds one
/// pill for the given text/icon/sequence identity.
pub fn toast_pill(
    theme: &tok::Theme,
    label: &str,
    icon: Option<&'static str>,
    seq: u64,
    reduced_motion: bool,
    rel_x: f32,
    rel_y: f32,
    rel_w: f32,
) -> El {
    let transition = if reduced_motion {
        Transition::opacity()
    } else {
        Transition::opacity().combined(Transition::scale(0.92))
    };
    let mut pill = row().gap(8.0).items_center();
    if let Some(glyph) = icon {
        pill = pill.child(
            text(glyph.to_owned())
                .font(TextStyle::new(16.0, 400.0).family(Family::Named("lucide")))
                .color(theme.text)
                .a11y_hidden(),
        );
    }
    // Dart toasts elide (toasts.dart:299,313): a long label (a media
    // title or URL) truncates inside the pill, never past rel_w.
    pill = pill.child(
        text(label.to_owned())
            .truncate()
            .max_w((rel_w - 28.0).max(1.0))
            .font(type_::LABEL)
            .color(theme.text),
    );
    row()
        .key(format!("toast-{seq}"))
        .absolute(rel_x, rel_y)
        .w(rel_w.max(1.0))
        .justify_center()
        .a11y_hidden()
        .transition(transition)
        .transition_opacity_motion(
            Curve::tween(0.12, Easing::EASE_OUT),
            Curve::tween(0.18, Easing::EASE_IN),
        )
        .child(
            el().px(14.0)
                .py(8.0)
                .center()
                .radius(20.0)
                .fill(theme.card.alpha(0.95))
                .shadow(2.0, 12.0, Color::BLACK.alpha(0.35))
                .child(pill),
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_toast_replaces_previous_and_bumps_sequence() {
        let mut toasts: ToastState<()> = ToastState::new();
        assert_eq!(toasts.seq(), 0);
        toasts.show_text("first", 10.0);
        let first = toasts.current().expect("first toast").clone();
        assert_eq!(first.text, "first");
        assert_eq!(first.duration, DEFAULT_TOAST_SECS);
        assert!(first.kind.is_none());

        toasts.show_text("second", 10.5);
        let second = toasts.current().expect("second toast");
        assert_eq!(second.text, "second", "a new toast replaces the old one");
        assert!(second.seq > first.seq, "the sequence bumps so the pill remounts");
        assert_eq!(toasts.seq(), second.seq);
    }

    #[test]
    fn text_toast_expires_on_caller_clock_not_before() {
        let mut toasts: ToastState<()> = ToastState::new();
        assert_eq!(toasts.poll(0.0), ToastPoll::Idle);
        toasts.show_text("copied", 10.0);
        assert!(
            matches!(toasts.poll(11.0), ToastPoll::Pending(left) if (left - 0.8).abs() < 1e-9),
            "1.0 s in: still up with ~0.8 s left"
        );
        assert!(toasts.current().is_some(), "1.0 s in: still up");
        assert_eq!(toasts.poll(11.8), ToastPoll::Expired, "at 1.8 s: expired");
        assert!(toasts.current().is_none());
        assert_eq!(toasts.poll(20.0), ToastPoll::Idle, "no toast, no change");
    }

    #[test]
    fn kind_toast_selective_clear_and_replace() {
        let mut toasts: ToastState<u8> = ToastState::new();
        toasts.show("", None, Some(1), 0.7, 3.0);
        assert_eq!(toasts.current().and_then(|t| t.kind), Some(1));
        toasts.show_text("Image copied", 4.0);
        assert_eq!(toasts.current().and_then(|t| t.kind), None);
        // A session reset must not swallow a text toast…
        toasts.clear_kind();
        assert!(toasts.current().is_some(), "text toast survives a kind clear");
        // …but must drop a kind-carrying pill.
        toasts.show("", None, Some(3), 0.7, 5.0);
        toasts.clear_kind();
        assert!(toasts.current().is_none(), "kind toast is cleared");
        // Plain clear drops anything; seq persists across clears.
        let seq = toasts.seq();
        toasts.show_text("again", 6.0);
        toasts.clear();
        assert!(toasts.is_empty());
        assert!(toasts.seq() > seq);
    }

    #[test]
    fn pill_mounts_and_expires_through_a_runtime() {
        use rune::{Env, Runtime, Tx};

        struct App {
            toasts: ToastState<()>,
        }

        fn view(app: &App, _cx: &mut rune::Cx<App>) -> El {
            let theme = tok::theme(true);
            match app.toasts.current() {
                Some(t) if t.kind.is_none() => {
                    let pill = toast_pill(&theme, &t.text, t.icon, t.seq, false, 0.0, 100.0, 400.0);
                    el().size(400.0, 200.0).child(pill)
                }
                _ => el().size(400.0, 200.0),
            }
        }

        fn poll(app: &mut App, now: f64, tx: &mut Tx) -> bool {
            match app.toasts.poll(now) {
                ToastPoll::Expired => {
                    tx.animated();
                    true
                }
                ToastPoll::Pending(left) => {
                    tx.wake_after(std::time::Duration::from_secs_f64(left.clamp(0.01, 1.8)));
                    false
                }
                ToastPoll::Idle => false,
            }
        }

        let mut rt = Runtime::new(
            App {
                toasts: ToastState::new(),
            },
            view,
            (400.0, 200.0),
            Env::new(true, 1.0),
        );
        rt.poll = Some(poll);
        rt.frame(0.0);
        rt.frame(1.0 / 60.0);

        rt.update(|app, tx| app.toasts.show_text("Link copied", tx.clock()));
        rt.frame(1.0 / 60.0);
        let key = format!("toast-{}", rt.state.toasts.seq());
        assert!(rt.find(&key).is_some(), "the toast pill mounts: {key}");
        assert!(rt.state.toasts.current().is_some());

        for _ in 0..140 {
            rt.frame(1.0 / 60.0);
        }
        assert!(rt.state.toasts.current().is_none(), "the toast expires via poll");
        assert!(rt.find(&key).is_none(), "the toast pill unmounts");
    }
}
