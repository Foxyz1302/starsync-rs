//! The `El` tree builders. No logic lives here: builders read state
//! and attach handlers that call `state`/`sync` methods.
//!
//! The shell (Dart `shell/app_shell.dart`): a persistent 60 px party
//! strip over a tab body (Library/Settings; Schedule omitted as a
//! deferred extra). While a session is open the player owns the body
//! (interim layer model — Dart's mini player is the q6 layer slice).

pub(crate) mod chat;
pub(crate) mod home;
pub(crate) mod party;
pub(crate) mod session;
pub(crate) mod settings;

use leaf_ui::toast_pill;
use rune::tok::Theme;
use rune::{Curve, Cx, Easing, El, Transition, col, el, row};

use crate::state::{ShellTab, State};

/// Flutter's one shell curve `fastEaseInToSlowEaseOut`
/// (`shell/motion.dart:8`, `easeTime` 320 ms), as a Rune cubic-bezier
/// tween: Flutter's curve is cubic(0.4, 0, 0.2, 1) — this pin's
/// `Easing::cubic` expresses it exactly, so durations + curve both
/// match; only the fade-through two-phase sequencing (35% dead-time,
/// motion.dart:12-54) has no Rune primitive and is approximated by a
/// single 360 ms fade+scale (audit §1d).
pub(crate) const EASE: Easing = Easing::cubic(0.4, 0.0, 0.2, 1.0);

pub(crate) fn ease_tween(dur: f32) -> Curve {
    Curve::tween(dur, EASE)
}

/// The theme follows the system appearance (`cx.system_dark()`),
/// replacing the hard-coded dark. Flutter itself is dark-only today
/// (`ThemeData.dark()`, app.dart:17), so light mode follows Rune's
/// light theme roles; the exact Flutter ColorScheme hexes are
/// version defaults and remain unsampled (audit Unknowns #1).
pub(crate) fn theme(dark: bool) -> Theme {
    rune::tok::theme(dark)
}

/// Brand accent: Flutter's `scheme.primary` is the Material dark
/// lavender (seed purple family). Of Rune's six accents
/// (`tok::ACCENT_NAMES`: blue/purple/pink/orange/green/graphite),
/// index 1 "purple" (hue 300, lightness .66 dark) is closest;
/// index 0 blue was the old interim pin. Gap: hue 300 vs Flutter's
/// ~270 lavender — inexact until the Flutter primary is sampled
/// from a running build (audit D4).
pub(crate) fn primary(dark: bool) -> rune::Color {
    rune::tok::accent(1, dark)
}

/// Strip compact breakpoint (party_strip.dart:41 `stripCompactBelow`).
pub(crate) const STRIP_COMPACT_BELOW: f32 = 1100.0;

const WINDOW_CORNER_RADIUS: f32 = 12.0;

/// Desktop window corners on the shell root, runebooru's proven
/// pattern (`view/mod.rs:60-111` there): maximized/fullscreen
/// squares every corner; a tiled edge squares its adjacent corners
/// (`cx.tiled_edges()`); elsewhere/headless the 12 pt radius stays.
/// Upstream replacement pending a future pin bump: PR #7948
/// (single-surface Wayland 4-corner CSD rounding) supersedes this
/// app-side workaround — not in pin f1e6c9abc, do not bump for it.
pub(crate) fn window_corners(el: El, cx: &Cx<State>) -> El {
    if cfg!(target_os = "android") {
        return el;
    }
    let radii = if cx.is_maximized() || cx.is_full_screen() {
        [0.0; 4]
    } else {
        match cx.tiled_edges() {
            Some(tiled) => [
                if tiled.top || tiled.left { 0.0 } else { WINDOW_CORNER_RADIUS },
                if tiled.top || tiled.right { 0.0 } else { WINDOW_CORNER_RADIUS },
                if tiled.bottom || tiled.right { 0.0 } else { WINDOW_CORNER_RADIUS },
                if tiled.bottom || tiled.left { 0.0 } else { WINDOW_CORNER_RADIUS },
            ],
            None => [WINDOW_CORNER_RADIUS; 4],
        }
    };
    if radii == [0.0; 4] {
        el
    } else if radii == [WINDOW_CORNER_RADIUS; 4] {
        el.radius(WINDOW_CORNER_RADIUS).clip_rounded(WINDOW_CORNER_RADIUS)
    } else {
        el.corners(radii).clip_corners(radii)
    }
}

pub(crate) fn view(s: &State, cx: &mut Cx<State>) -> El {
    let dark = cx.system_dark();
    let t = theme(dark);
    let (win_w, win_h) = cx.window_size();
    let compact = win_w < STRIP_COMPACT_BELOW;
    let insets = cx.chrome_insets();

    let (body_key, body): (&str, El) = if s.player_open() {
        ("player", session::session_view(s, cx, dark))
    } else {
        match s.tab {
            ShellTab::Library => ("library", home::home_view(s, cx, dark)),
            ShellTab::Settings => ("settings", settings::settings_view(s, dark)),
        }
    };
    // Fade-through approximation: 360 ms fade + 0.985 scale, keyed by
    // what the body shows (motion.dart:20-54; two-phase dead-time not
    // replicable at this pin).
    let body_el = el()
        .key(format!("body-{body_key}"))
        .w_full()
        .grow(1.0)
        .transition(
            Transition::opacity().combined(Transition::scale(0.985)),
        )
        .transition_motion(ease_tween(0.36), Curve::tween(0.36, Easing::EASE_IN))
        .child(body);

    let mut body_row = row().key("shell-body").w_full().grow(1.0).child(body_el);
    if s.chat_open && s.sync.is_some() {
        body_row = body_row.child(chat::chat_panel(s, &t));
    }

    let mut root = col()
        .key("shell")
        .w_full()
        .h_full()
        .fill(t.bg)
        .on_pointer_move_local(|s: &mut State, _p, tx: &mut rune::Tx| {
            s.note_pointer(tx.clock());
        })
        .on_key_up(session::space_key_up)
        .on_key_preview(session::chat_tab_preview)
        .child(party::party_strip(s, &t, dark, compact, insets.leading, insets.trailing));
    if s.player_open() {
        if let Some(panel) = party::person_panel(s, &t) {
            // The person panel hangs under the strip in the player
            // body (the floating popover reskin is the q6 chat/
            // people-card work; actions already mirror Dart).
            root = root.child(panel);
        }
    }
    root = root.child(body_row);
    if let Some(toast) = s.toasts.current() {
        if toast.kind.is_none() {
            let pill = toast_pill(
                &t,
                &toast.text,
                toast.icon,
                toast.seq,
                false,
                16.0,
                (win_h - 72.0).max(68.0),
                360.0,
            );
            root = root.child(pill);
        }
    }
    window_corners(root, cx)
}
