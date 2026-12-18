//! Reusable Rune UI pieces: the transient toast system and image fade-ins.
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
//!
//! [`fade_in_image`] and [`fade_in_keyed`] give any image a short opacity
//! fade on mount and remount (including virtual-list remounts, which Rune
//! presence transitions skip) and a shorter fade on removal. Keys include
//! the decoded image id, so swapping to a new decode remounts and
//! crossfades instead of changing pixels in place.

use rune::tok::{self, type_};
use rune::{
    Anim, Beat, Color, Curve, Easing, El, Family, Image, Sequence, SurfaceFit, TextStyle,
    Transition, el, row, text,
};

/// Image fade-in duration in seconds (ease-out; 180 ms like the Flutter
/// image fade).
pub const IMAGE_FADE_IN_SECS: f64 = 0.18;
/// Image fade-out duration in seconds on removal/replacement.
pub const IMAGE_FADE_OUT_SECS: f64 = 0.12;

const IMAGE_FADE_IN_BEATS: &[Beat] = &[
    Beat::new(0.0).opacity(0.0),
    Beat::new(IMAGE_FADE_IN_SECS).opacity(1.0).easing(Easing::EASE_OUT),
];

/// A finite one-shot opacity fade from transparent to the element's own
/// opacity. Rune's sequence track plays on every mount (including
/// virtual-list remounts and unprompted poll commits) and settles to no
/// scheduled frames once complete; Reduce Motion lands it at rest.
pub fn fade_in_sequence() -> Sequence {
    Sequence::new(IMAGE_FADE_IN_BEATS)
}

/// Key for an image fade node: `prefix` suffixed with the decoded image
/// id, so a different decode remounts and crossfades while the same
/// decode keeps its key across unrelated rebuilds.
pub fn image_fade_key(prefix: impl AsRef<str>, image: &Image) -> String {
    let id = image.id();
    let mut key = String::with_capacity(prefix.as_ref().len() + 17);
    key.push_str(prefix.as_ref());
    key.push('-');
    for byte in &id[..8] {
        use std::fmt::Write as _;
        let _ = write!(key, "{byte:02x}");
    }
    key
}

/// Apply the fade-in presence style to an existing element: keeps the
/// caller's geometry and children, sets `key`, plays the fade-in sequence
/// on mount/remount, and fades opacity out over 120 ms on removal. The
/// entrance uses the renderer-owned sequence track because Rune presence
/// transitions deliberately skip virtual-list remounts and unprompted
/// commits; the exit uses an asymmetric opacity-only presence transition
/// so an image swap crossfades when its commit is animated.
pub fn fade_in_keyed(el: El, key: impl Into<String>) -> El {
    el.key(key.into())
        .transition(Transition::asymmetric(
            Transition::identity(),
            Transition::opacity(),
        ))
        .transition_opacity_motion(
            Anim::INSTANT,
            Curve::tween(IMAGE_FADE_OUT_SECS as f32, Easing::EASE_IN),
        )
        .sequence(fade_in_sequence())
}

/// Wrap [child] in a full-box absolute layer that fades in on mount and
/// remount and fades out on removal. Useful over a placeholder kept as
/// the parent's background/icon.
pub fn fade_in_layer(key: impl Into<String>, child: El) -> El {
    fade_in_keyed(
        el()
            .absolute(0.0, 0.0)
            .w_full()
            .h_full()
            .a11y_hidden(),
        key,
    )
    .child(child)
}

/// Full-box image layer for [image] with fit [fit], keyed by `prefix` plus
/// the image identity and faded in/out. Place it over the placeholder
/// inside a sized, clipped parent so the placeholder shows while loading
/// and the picture fades in without popping.
pub fn fade_in_image(image: &Image, prefix: impl AsRef<str>, fit: SurfaceFit) -> El {
    fade_in_layer(
        image_fade_key(prefix, image),
        el()
            .w_full()
            .h_full()
            .pixels_fit(image.pixels(), fit)
            .a11y_hidden(),
    )
}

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

    const RED_PNG: &[u8] = &[
        0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48,
        0x44, 0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x02, 0x00, 0x00,
        0x00, 0x90, 0x77, 0x53, 0xde, 0x00, 0x00, 0x00, 0x0c, 0x49, 0x44, 0x41, 0x54, 0x78,
        0x9c, 0x63, 0xf8, 0xcf, 0xc0, 0x00, 0x00, 0x03, 0x01, 0x01, 0x00, 0xc9, 0xfe, 0x92,
        0xef, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4e, 0x44, 0xae, 0x42, 0x60, 0x82,
    ];
    const GREEN_PNG: &[u8] = &[
        0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48,
        0x44, 0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x02, 0x00, 0x00,
        0x00, 0x90, 0x77, 0x53, 0xde, 0x00, 0x00, 0x00, 0x0c, 0x49, 0x44, 0x41, 0x54, 0x78,
        0x9c, 0x63, 0x60, 0xf8, 0xcf, 0x00, 0x00, 0x02, 0x02, 0x01, 0x00, 0x7b, 0x09, 0x81,
        0x78, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4e, 0x44, 0xae, 0x42, 0x60, 0x82,
    ];

    fn ready_image(cache: &rune::ImageCache, bytes: &'static [u8]) -> Image {
        let image = cache.load_scaled(bytes, 64.0, 1.0);
        image.wait().expect("tiny png decodes");
        image
    }

    fn layer_opacity<T: 'static>(rt: &rune::Runtime<T>, prefix: &str) -> Option<(String, f32, bool)> {
        rt.elements()
            .into_iter()
            .find(|e| e.key.as_deref().is_some_and(|k| k.starts_with(prefix)))
            .map(|e| (e.key.unwrap_or_default(), e.opacity, e.exiting))
    }

    #[test]
    fn image_fade_mounts_settles_swaps_and_remounts_through_a_runtime() {
        use rune::{Env, Runtime};

        struct App {
            red: Image,
            green: Image,
            show: bool,
            use_green: bool,
        }

        fn view(app: &App, _cx: &mut rune::Cx<App>) -> El {
            let image = if app.use_green { &app.green } else { &app.red };
            let mut root = el().size(120.0, 120.0).fill(Color::BLACK);
            if app.show {
                root = root.child(fade_in_image(image, "card-pic", SurfaceFit::Fill));
            }
            root
        }

        let cache = rune::ImageCache::new(std::sync::Arc::new(|| {}));
        let red = ready_image(&cache, RED_PNG);
        let green = ready_image(&cache, GREEN_PNG);
        let red_key = image_fade_key("card-pic", &red);
        let green_key = image_fade_key("card-pic", &green);
        assert_ne!(red_key, green_key, "a new decode gets a new key");
        let mut rt = Runtime::new(
            App { red, green, show: false, use_green: false },
            view,
            (120.0, 120.0),
            Env::new(true, 1.0),
        );
        rt.core_mut().enable_motion_needs_cause();
        rt.frame(0.0);
        assert!(rt.find(&red_key).is_none());

        // Mounts play the sequence fade and settle with no remaining wake.
        rt.update(|app, tx| {
            app.show = true;
            tx.animated();
        });
        rt.frame(1.0 / 60.0);
        let (_, early, _) = layer_opacity(&rt, &red_key).expect("fade layer mounts");
        assert!(early < 0.99, "mounted image starts faded in, opacity {early}");
        for _ in 0..20 {
            rt.frame(1.0 / 60.0);
        }
        let (_, settled, _) = layer_opacity(&rt, &red_key).expect("fade layer stays");
        assert!(settled > 0.99, "fade settles to opaque: {settled}");
        assert_eq!(rt.wake_deadline(), None, "settled fade burns no frames");

        // Swapping the decode keys a new layer, crossfading the old one out.
        rt.update(|app, tx| {
            app.use_green = true;
            tx.animated();
        });
        rt.frame(1.0 / 60.0);
        let (_, entering, _) = layer_opacity(&rt, &green_key).expect("new image layer mounts");
        assert!(entering < 0.99, "swapped image fades in: {entering}");
        let old = rt
            .elements()
            .into_iter()
            .find(|e| e.key.as_deref() == Some(red_key.as_str()))
            .expect("old image exits while fading");
        assert!(old.exiting || old.opacity < 0.99, "old image is exiting, opacity {}", old.opacity);
        for _ in 0..20 {
            rt.frame(1.0 / 60.0);
        }
        assert!(rt.find(&red_key).is_none(), "old image unmounts after the exit");
        let (_, settled_green, _) = layer_opacity(&rt, &green_key).expect("new layer stays");
        assert!(settled_green > 0.99);

        // An unprompted remount (no tx.animated, as a poll or scroll remount)
        // after a real unmount still replays the sequence fade, even though
        // Rune suppresses presence transitions in unprompted commits.
        rt.update(|app, tx| {
            app.show = false;
            tx.instant();
        });
        rt.frame(1.0 / 60.0);
        assert!(rt.find(&green_key).is_none(), "instant unmount removes the image");
        rt.update(|app, _tx| app.show = true);
        rt.frame(1.0 / 60.0);
        let (_, remounted, _) = layer_opacity(&rt, &green_key).expect("remounted layer");
        assert!(remounted < 0.99, "remount replays the fade: {remounted}");
    }

    #[test]
    fn virtual_row_remount_replays_image_fade() {
        use rune::{Env, GrowthSpec, Runtime, ScrollSpec, col};

        fn view(_: &(), _cx: &mut rune::Cx<()>) -> El {
            col()
                .key("scroll")
                .size(300.0, 240.0)
                .scroll(ScrollSpec { stick_bottom: false })
                .child(
                    col()
                        .key("rows")
                        .w_full()
                        .growth(GrowthSpec::default())
                        .virtual_rows(
                            80,
                            40.0,
                            |_: &(), i| format!("row-{i}").into(),
                            |_: &(), i| {
                                el().key(format!("row-{i}")).w_full().h(40.0).child(
                                    fade_in_layer(
                                        format!("row-fade-{i}"),
                                        el().w_full().h_full().fill(Color::WHITE),
                                    ),
                                )
                            },
                        ),
                )
        }

        let mut rt = Runtime::new((), view, (300.0, 240.0), Env::new(true, 1.0));
        rt.core_mut().enable_motion_needs_cause();
        rt.frame(0.0);
        for _ in 0..30 {
            rt.frame(1.0 / 60.0);
        }
        let before: Vec<String> = rt
            .elements()
            .into_iter()
            .filter_map(|e| e.key)
            .filter(|k| k.starts_with("row-fade-"))
            .collect();
        assert!(!before.is_empty(), "initial virtual rows mount");

        rt.wheel(150.0, 120.0, -360.0);
        rt.frame(1.0 / 60.0);
        let fresh = rt
            .elements()
            .into_iter()
            .find(|e| {
                e.key.as_deref().is_some_and(|k| {
                    k.starts_with("row-fade-") && !before.iter().any(|b| b == k)
                })
            })
            .expect("scrolling mounts a new virtual row");
        assert!(
            fresh.opacity < 0.99,
            "a virtual remount fades in, opacity {} ({:?})",
            fresh.opacity,
            fresh.key
        );
    }

    #[test]
    fn fade_in_sequence_respects_reduced_motion() {
        use rune::{Env, Runtime};

        struct App {
            image: Image,
            show: bool,
        }
        fn view(app: &App, _cx: &mut rune::Cx<App>) -> El {
            let mut root = el().size(80.0, 80.0).fill(Color::BLACK);
            if app.show {
                root = root.child(fade_in_image(&app.image, "reduced-pic", SurfaceFit::Fill));
            }
            root
        }
        let cache = rune::ImageCache::new(std::sync::Arc::new(|| {}));
        let image = ready_image(&cache, RED_PNG);
        let key = image_fade_key("reduced-pic", &image);
        let mut rt = Runtime::new(
            App { image, show: false },
            view,
            (80.0, 80.0),
            Env::new(true, 1.0),
        );
        rt.set_system_reduced_motion(true);
        rt.frame(0.0);
        rt.update(|app, tx| {
            app.show = true;
            tx.animated();
        });
        rt.frame(1.0 / 60.0);
        let (_, op, _) = layer_opacity(&rt, &key).expect("image mounts under reduced motion");
        assert!((op - 1.0).abs() < 1e-3, "reduced motion lands the fade at rest: {op}");
    }
}
