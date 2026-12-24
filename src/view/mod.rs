//! The `El` tree builders. No logic lives here: builders read state
//! and attach handlers that call `state`/`sync` methods.
//!
//! The shell (Dart `shell/app_shell.dart`): a persistent 60 px party
//! strip over a tab body (Library/Schedule/Settings). While a session is open the player owns the body
//! (interim layer model — Dart's mini player is the q6 layer slice).

pub(crate) mod chat;
pub(crate) mod details;

pub(crate) use details::premiere_date as details_premiere_date;
pub(crate) mod icons;
pub(crate) mod identification;
pub(crate) mod image_lab;
pub(crate) mod interaction;
pub(crate) mod join;
pub(crate) mod library;
pub(crate) mod library_bar;
pub(crate) mod menu;
pub(crate) mod mini_player;
pub(crate) mod party;
pub(crate) mod profile;
pub(crate) mod profile_edit;
pub(crate) mod queue_panel;
pub(crate) mod session;
pub(crate) mod shot_overlay;
pub(crate) mod settings;
pub(crate) mod settings_party;
pub(crate) mod toasts;

use rune::tok::{self, Theme, type_};
use rune::{Curve, Cx, Easing, El, Transition, col, el, row, text};

use crate::state::{ShellTab, State};
use crate::update::{ChangeKind, ReleaseNotes, UpdatePhase};
use crate::view::icons::glyphs;
use crate::view::interaction::PressFeedback;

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

/// Short pop-in for menus, cards and dialogs: opacity + subtle scale
/// (anchored variant for popovers pointing at a corner), 160 ms ease-out
/// in and 120 ms ease-in out.
pub(crate) trait PopTransition: Sized {
    fn pop_in(self) -> Self;
    fn pop_in_anchored(self, anchor: rune::Vec2) -> Self;
    /// Opacity-only entrance/exit for scrims and full-window layers.
    fn scrim_fade(self) -> Self;
}

impl PopTransition for El {
    fn pop_in(self) -> Self {
        self.transition(Transition::opacity().combined(Transition::scale(0.96)))
            .transition_motion(ease_tween(0.16), Curve::tween(0.12, Easing::EASE_IN))
    }

    fn pop_in_anchored(self, anchor: rune::Vec2) -> Self {
        self.transition(
            Transition::opacity().combined(Transition::scale_anchor(0.96, anchor)),
        )
        .transition_motion(ease_tween(0.16), Curve::tween(0.12, Easing::EASE_IN))
    }

    fn scrim_fade(self) -> Self {
        self.transition(Transition::opacity())
            .transition_motion(ease_tween(0.18), Curve::tween(0.12, Easing::EASE_IN))
    }
}

/// The theme follows the Look & Feel setting (System tracks
/// `cx.system_dark()`; Light/Dark force it), replacing the hard-coded
/// dark. Flutter itself is dark-only today (`ThemeData.dark()`,
/// app.dart:17), so light mode follows Rune's light theme roles; the
/// exact Flutter ColorScheme hexes are version defaults and remain
/// unsampled (audit Unknowns #1).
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

/// A Flutter-style ARGB colour (`0xAARRGGBB` — Dart `Color(0x…)`,
/// Material constants like `Colors.amber`) as a Rune colour: the
/// bytes rotate into `Color::srgba`'s `0xRRGGBBAA` order. Sites
/// written directly in RRGGBBAA (alpha last — the Minimal glass
/// colours in session.rs/queue_panel.rs) stay `Color::srgba`.
pub(crate) fn argb(v: u32) -> rune::Color {
    rune::Color::srgba(((v & 0x00FF_FFFF) << 8) | (v >> 24))
}

#[cfg(test)]
mod argb_tests {
    use super::argb;

    fn decoded(byte: u8) -> f32 {
        rune::color::srgb_decode(f32::from(byte) / 255.0)
    }

    #[test]
    fn argb_rotates_alpha_first_literals() {
        // Material amber, opaque.
        let c = argb(0xFFFFC107);
        assert!((c.a - 1.0).abs() < 1e-6, "alpha: {}", c.a);
        assert!((c.r - decoded(0xFF)).abs() < 1e-6);
        assert!((c.g - decoded(0xC1)).abs() < 1e-6);
        assert!((c.b - decoded(0x07)).abs() < 1e-6);
        // Black at 80%.
        let c = argb(0xCC000000);
        assert!((c.a - 0.8).abs() < 1e-6, "alpha: {}", c.a);
        assert!(c.r.abs() < 1e-6 && c.g.abs() < 1e-6 && c.b.abs() < 1e-6);
        // White at 12% (0x1F/0xFF).
        let c = argb(0x1FFFFFFF);
        assert!((c.a - 31.0 / 255.0).abs() < 1e-6, "alpha: {}", c.a);
        assert!((c.r - 1.0).abs() < 1e-6 && (c.g - 1.0).abs() < 1e-6 && (c.b - 1.0).abs() < 1e-6);
        // And the helper agrees with the hand-rotated srgba form.
        assert_eq!(argb(0xCC0E0E12), rune::Color::srgba(0x0E0E12CC));
    }
}

/// Strip compact breakpoint (party_strip.dart:41 `stripCompactBelow`).
pub(crate) const STRIP_COMPACT_BELOW: f32 = 1100.0;

const WINDOW_CORNER_RADIUS: f32 = 12.0;

/// Desktop window corners on the shell root, runebooru's proven
/// pattern (`view/mod.rs:60-111` there): maximized/fullscreen
/// squares every corner; a tiled edge squares its adjacent corners
/// (`cx.tiled_edges()`); elsewhere/headless the 12 pt radius stays.
/// Upstream PR #7948 (single-surface Wayland 4-corner CSD rounding)
/// is already in this pin (75cc05ae8); we keep the app-side pattern
/// for now (proven on this machine at this pin) and must not stack
/// extra rounding — double-rounding on GNOME-Wayland is the
/// owner-windowed-verification keep-vs-retire question (AGENTS.md).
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
    let dark = s.settings.is_dark(cx.system_dark());
    let t = theme(dark);
    // Rune's own-frame caption buttons (minimize/maximize/close) follow
    // the app's Look & Feel palette instead of the OS scheme.
    cx.caption_color(t.text);
    // Debug Image Lab owns the whole window when opened with
    // `--scene image-lab`; normal navigation never sets it.
    if s.image_lab.is_some() {
        let lab = image_lab::image_lab_view(s, cx);
        return window_corners(lab, cx);
    }
    // Flutter's InkWell/buttons show the pointing hand by default; the
    // pin's press_cursor gives every on_press element that cursor unless
    // it sets its own (disabled controls stay arrow).
    cx.press_cursor(rune::Cursor::Pointer);
    cx.help_look(rune::HelpLook::system(dark).fade(0.12, 0.08, 0.96));
    let (win_w, win_h) = cx.window_size();
    let compact = win_w < STRIP_COMPACT_BELOW;
    let insets = cx.chrome_insets();

    let band_h = update_band_height(s);
    // The tab body width (Dart `_playerLayer(area)`): the window minus
    // the chat dock only while chat is actually open. The details dock
    // does not reserve — the mini overlays it. The Library view gets
    // this actual body width so its card/grid/virtualization geometry
    // never lays out against the full window behind the chat panel.
    let body_w = (win_w - if s.chat_open && s.sync.is_some() { chat::CHAT_PANEL_WIDTH } else { 0.0 }).max(1.0);
    let mode = s.player_mode();
    // Dart AppShell: `if (!_fullscreen) PartyStrip(...)`, and the
    // strip is the 60 pt band above the body — fullscreen hands the
    // whole window to the body (session_player fills it).
    let body_top = if s.fullscreen { 0.0 } else { 60.0 + band_h };
    let body_h = (win_h - body_top).max(1.0);
    let (body_key, body): (&str, El) = if mode == crate::state::PlayerMode::Full {
        ("player", session::session_view(s, cx, dark))
    } else {
        match s.tab {
            ShellTab::Library => ("library", library::library_view(s, dark, body_w)),
            ShellTab::Schedule => ("schedule", crate::schedule::view::board(s, dark, body_w, body_h, body_top)),
            ShellTab::Settings => ("settings", settings::settings_view(s, dark, body_w)),
        }
    };
    // Fade-through approximation: 360 ms fade + 0.985 scale, keyed by
    // what the body shows (motion.dart:20-54; two-phase dead-time not
    // replicable at this pin).
    let body_el = el()
        .key(format!("body-{body_key}"))
        .w_full()
        .min_w(0.0)
        .min_h(0.0)
        .grow(1.0)
        .transition(
            Transition::opacity().combined(Transition::scale(0.985)),
        )
        .transition_motion(ease_tween(0.36), Curve::tween(0.36, Easing::EASE_IN))
        .child(body);

    let mut body_row = row().key("shell-body").w_full().min_h(0.0).grow(1.0).child(body_el);
    // Details panel: docked 400 px at window ≥1000 (slide-in 320 ms
    // offset+fade; Dart's 0↔400 width animation has no proven Rune
    // layout-track equivalent at this pin — flagged), floating
    // card below that (library_tab.dart:327-361).
    let details_showing = s.details.is_some()
        && s.tab == ShellTab::Library
        && s.library_source == crate::state::LibrarySource::Jellyfin
        && mode != crate::state::PlayerMode::Full;
    // Dock/float decisions use the BODY width (window minus the
    // chat dock, library_tab.dart's LayoutBuilder box): with chat
    // open the details panel must never cover it (parity-1 owner
    // finding: strip chat "doesn't show" under the float).
    if details_showing && body_w >= 1000.0 {
        body_row = body_row.child(
            el().key("details-dock")
                .w(400.0)
                .min_h(0.0)
                .h_full()
                .transition(
                    Transition::offset(400.0, 0.0).combined(Transition::opacity()),
                )
                .transition_motion(ease_tween(0.32), Curve::tween(0.32, Easing::EASE_IN))
                .child(details::details_panel(s, &t, dark, false)),
        );
    }
    if s.chat_open && s.sync.is_some() {
        body_row = body_row.child(chat::chat_panel(s, &t, dark));
    }
    // The floating mini player (Dart's `_playerLayer`): absolute over
    // the whole body row — outside the tab body's fade-through
    // wrapper and the details dock alike, snapped in the
    // body-minus-chat area above.
    if mode == crate::state::PlayerMode::Mini {
        body_row = body_row.child(mini_player::mini_player(s, dark, body_w, body_h, body_top));
    }

    let mut root = col()
        .key("shell")
        .w_full()
        .h_full()
        // Dart Scaffold: `backgroundColor: _fullscreen ? Colors.black : scheme.surface`.
        .fill(if s.fullscreen { rune::Color::BLACK } else { t.bg })
        .on_pointer_move_local(|s: &mut State, p, tx: &mut rune::Tx| {
            // AFK stamp only (Dart's root Listener markInput); the
            // player frame owns its controls' wake clock. Bookkeeping
            // changes nothing the view reads, so never commit a view
            // for a window-wide move.
            s.note_pointer(tx.clock(), p.window_x, p.window_y);
            tx.live_only();
        })
        .on_any_press(|s: &mut State, _b, _e, tx: &mut rune::Tx| {
            // Any pointer use anywhere is activity (auto sit-out).
            s.mark_input_clock(tx.clock());
        })
        .on_key_up(session::space_key_up)
        .on_key_preview(session::playback_preview);
    // Leave the avatar picker and an existing handoff in control of their drops.
    if !s.picker_open && s.handoff.is_none() && s.offer.is_none() {
        root = root.on_drop_files(State::drop_media_files).on_drop_text(State::drop_media_text);
    }
    if !s.fullscreen {
        root = root.child(party::party_strip(s, &t, dark, compact, insets.leading, insets.trailing));
    }
    // Update band across the top of the window (Dart UpdateBar in
    // AppShell): between the strip and the body, never over the full
    // player while a video is on or in fullscreen.
    if let Some(band) = update_band(s, &t, dark) {
        root = root.child(band);
    }
    root = root.child(body_row);
    // Join popover: dim barrier + card at the strip's bottom-right
    // (Dart Alignment(0.8,-0.75), black26 barrier) — runebooru's
    // proven in-window layer pattern (controls.rs:460-490 there):
    // a full-window layer, scrim under a `modal(true)` panel with
    // focus returning to the trigger. (`Tx::popup_menu` is a no-op
    // on Linux at this pin; `El::anchored` exists at the pin —
    // crates/rune/src/el/anchor.rs — but its headless hit rects
    // missed the card in our Runtime tests, so the layer pattern
    // runebooru ships on this machine wins.)
    if s.join_open {
        root = root.child(
            el().key("join-layer")
                .scrim_fade()
                .absolute(0.0, 0.0)
                .w_full()
                .h_full()
                .child(
                    el().key("join-scrim")
                        .absolute(0.0, 0.0)
                        .w_full()
                        .h_full()
                        .fill(rune::Color::BLACK.alpha(0.26))
                        .cursor(rune::Cursor::Default)
                        .on_press(|s: &mut State| s.close_join_popover()),
                )
                .child(
                    row()
                        .w_full()
                        .h_full()
                        .pt(68.0)
                        .pr(16.0)
                        .justify_end()
                        .items_start()
                        .child(
                            join::join_card(s, &t, dark)
                                .role("dialog")
                                .modal(true, |s: &mut State| s.close_join_popover())
                                .modal_wheel_outside(false)
                                .focus_return("strip-join"),
                        ),
                ),
        );
    }
    if s.problem_open {
        root = root.child(problem_prompt(s, &t, dark, win_w));
    }
    // Leave-server confirm (Dart `_confirmLeave`): mini Esc asks
    // first. The copy adapts Dart's own-server wording (this port
    // has no embedded server yet).
    if s.leave_confirm_open {
        root = root.child(
            el().key("leave-confirm-layer")
                .scrim_fade()
                .absolute(0.0, 0.0)
                .w_full()
                .h_full()
                .child(
                    el().key("leave-confirm-scrim")
                        .absolute(0.0, 0.0)
                        .w_full()
                        .h_full()
                        .fill(rune::Color::BLACK.alpha(0.26))
                        .cursor(rune::Cursor::Default)
                        .on_press(|s: &mut State| s.cancel_leave_confirm()),
                )
                .child(
                    row().w_full().h_full().justify_center().items_center()
                        .child(
                            col().key("confirm-leave-card")
                                .w(340.0)
                                .gap(10.0)
                                .px(16.0)
                                .py(14.0)
                                .radius(16.0)
                                .fill(t.card)
                                .border(0.5, t.separator.alpha(0.5))
                                .modal(true, |s: &mut State| s.cancel_leave_confirm())
                                .child(text("Leave server?".to_owned()).font(rune::TextStyle::new(16.0, 700.0)).color(t.text))
                                .child(
                                    text("You go back to your own server. You can rejoin right away.".to_owned())
                                        .font(rune::TextStyle::new(13.0, 400.0))
                                        .color(t.text_secondary)
                                        .wrap(),
                                )
                                .child(
                                    row().gap(8.0).pt(4.0)
                                        .child(
                                            el().key("leave-cancel")
                                                .role("button")
                                                .label("Cancel".to_owned())
                                                .focusable(true)
                                                .px(12.0)
                                                .py(6.0)
                                                .radius(8.0)
                                                .fill(t.control_track)
                                                .cursor(rune::Cursor::Pointer)
                                                .hover(interaction::HOVER)
                                                .pressable()
                                                .on_press(|s: &mut State| s.cancel_leave_confirm())
                                                .child(text("Cancel".to_owned()).font(type_::LABEL).color(t.text)),
                                        )
                                        .child(
                                            el().key("confirm-leave")
                                                .role("button")
                                                .label("Leave".to_owned())
                                                .focusable(true)
                                                .px(12.0)
                                                .py(6.0)
                                                .radius(8.0)
                                                .fill(primary(dark))
                                                .cursor(rune::Cursor::Pointer)
                                                .hover(interaction::HOVER)
                                                .pressable()
                                                .on_press(|s: &mut State| s.confirm_leave())
                                                .child(text("Leave".to_owned()).font(type_::LABEL).color(rune::Color::WHITE)),
                                        ),
                                )
                                .pop_in(),
                        ),
                ),
        );
    }
    // Floating card (Dart library_tab.dart: `Positioned(right: 0,
    // width: 400)` inside the body box): its right edge sits 8pt
    // inside the body box at every width, so it can never cover the
    // chat dock (P0: at 720pt the old `max(8)` left clamp pushed it
    // 48pt over the chat panel). Below 408pt of body the card's left
    // edge goes off-box, as Dart's does (clipped by the window).
    if details_showing && body_w < 1000.0 {
        root = root.child(
            el().key("details-float")
                .w(400.0)
                .h((win_h - 76.0 - band_h).max(200.0))
                .absolute(body_w - 408.0, 68.0 + band_h)
                .transition(Transition::opacity().combined(Transition::offset(24.0, 0.0)))
                .transition_motion(ease_tween(0.18), Curve::tween(0.12, Easing::EASE_IN))
                .child(details::details_panel(s, &t, dark, true)),
        );
    }
    // Join offer: floating top-centre card over the body.
    if let Some(offer) = join::offer_card(s, &t, dark, win_w) {
        let card_w = 560.0f32.min((win_w - 32.0).max(240.0));
        root = root.child(offer.absolute(((win_w - card_w) / 2.0).max(8.0), 72.0 + band_h));
    }
    // Ctrl+V handoff card (Dart HandoffCard): what to do with the
    // pasted link/file; Esc or the scrim dismisses.
    if s.handoff.is_some() {
        root = root.child(
            el().key("handoff-layer")
                .scrim_fade()
                .absolute(0.0, 0.0)
                .w_full()
                .h_full()
                .child(
                    el().key("handoff-scrim")
                        .absolute(0.0, 0.0)
                        .w_full()
                        .h_full()
                        .fill(rune::Color::BLACK.alpha(0.26))
                        .cursor(rune::Cursor::Default)
                        .on_press(|s: &mut State| s.close_handoff()),
                )
                .child(
                    row().w_full().h_full().justify_center().items_center().padding(16.0)
                        .child(handoff_card(s, &t, dark)),
                ),
        );
    }
    // What's new (Dart `showWhatsNew`): a centred dimmed card on
    // the first start after an update (or from About / the band).
    if s.whatsnew_open {
        root = root.child(
            el().key("whatsnew-layer")
                .scrim_fade()
                .absolute(0.0, 0.0)
                .w_full()
                .h_full()
                .child(
                    el().key("whatsnew-scrim")
                        .absolute(0.0, 0.0)
                        .w_full()
                        .h_full()
                        .fill(rune::Color::BLACK.alpha(0.26))
                        .cursor(rune::Cursor::Default)
                        .on_press(|s: &mut State| s.dismiss_whats_new()),
                )
                .child(
                    row().w_full().h_full().justify_center().items_center().padding(16.0)
                        .child(whats_new_card(s, &t, dark, win_w, win_h)),
                ),
        );
    }
    // Settings → Updates → Show update (Dart showUpdateDialog with
    // UpdateBanner inside).
    if s.updater.dialog_open {
        root = root.child(
            el().key("update-dialog-layer")
                .scrim_fade()
                .absolute(0.0, 0.0)
                .w_full()
                .h_full()
                .child(
                    el().key("update-dialog-scrim")
                        .absolute(0.0, 0.0)
                        .w_full()
                        .h_full()
                        .fill(rune::Color::BLACK.alpha(0.54))
                        .cursor(rune::Cursor::Default)
                        .on_press(|s: &mut State| s.close_update_dialog()),
                )
                .child(
                    row().w_full().h_full().justify_center().items_center().padding(16.0)
                        .child(update_dialog_card(s, &t, dark)),
                ),
        );
    }
    // Channel downgrade confirmation (Dart AlertDialog "Go back to
    // stable X?").
    if s.updater.go_back_confirm.is_some() {
        root = root.child(
            el().key("update-go-back-layer")
                .scrim_fade()
                .absolute(0.0, 0.0)
                .w_full()
                .h_full()
                .child(
                    el().key("update-go-back-scrim")
                        .absolute(0.0, 0.0)
                        .w_full()
                        .h_full()
                        .fill(rune::Color::BLACK.alpha(0.54))
                        .cursor(rune::Cursor::Default)
                        .on_press(|s: &mut State| s.stay_on_test_build()),
                )
                .child(
                    row().w_full().h_full().justify_center().items_center().padding(16.0)
                        .child(go_back_dialog(s, &t, dark)),
                ),
        );
    }
    // First-join name prompt (Dart `askYourName`): a centred,
    // dimmed card over everything; OK saves + dials.
    if s.name_prompt_open {
        root = root.child(
            el().key("name-prompt-layer")
                .scrim_fade()
                .absolute(0.0, 0.0)
                .w_full()
                .h_full()
                .child(
                    el().key("name-prompt-scrim")
                        .absolute(0.0, 0.0)
                        .w_full()
                        .h_full()
                        .fill(rune::Color::BLACK.alpha(0.26))
                        .cursor(rune::Cursor::Default)
                        .on_press(|s: &mut State| s.name_prompt_cancel()),
                )
                .child(
                    row().w_full().h_full().justify_center().items_center().padding(16.0)
                        .child(profile::name_card(s, &t, dark)),
                ),
        );
    }
    // Members card (Dart `showMembersCard`, popover at
    // Alignment(0.7,-0.84)): top-right layer under the strip with a
    // click-away scrim; the card itself is modal (Esc closes).
    if s.members_open && s.sync.is_some() {
        root = root.child(
            el().key("members-layer")
                .scrim_fade()
                .absolute(0.0, 0.0)
                .w_full()
                .h_full()
                .child(
                    el().key("members-scrim")
                        .absolute(0.0, 0.0)
                        .w_full()
                        .h_full()
                        .cursor(rune::Cursor::Default)
                        .on_press(|s: &mut State| s.members_open = false),
                )
                .child(
                    row()
                        .w_full()
                        .h_full()
                        .pt(68.0)
                        .pr(16.0)
                        .justify_end()
                        .items_start()
                        .child(party::members_card(s, &t, dark)),
                ),
        );
    }
    // Recent-link context menu (Dart `_linkMenu`): a centred card
    // over a dim scrim (placement deviates from Dart's anchored
    // menu; the actions are Dart's).
    if let Some(menu_url) = s.link_menu_url.clone() {
        root = root.child(
            el().key("link-menu-layer")
                .scrim_fade()
                .absolute(0.0, 0.0)
                .w_full()
                .h_full()
                .child(
                    el().key("link-menu-scrim")
                        .absolute(0.0, 0.0)
                        .w_full()
                        .h_full()
                        .fill(rune::Color::BLACK.alpha(0.26))
                        .cursor(rune::Cursor::Default)
                        .on_press(|s: &mut State| s.link_menu_url = None),
                )
                .child(
                    row().w_full().h_full().justify_center().items_center().padding(16.0)
                        .child(library::link_menu_card(s, &t, dark, &menu_url).pop_in()),
                ),
        );
    }
    // Anchored context menus (Dart showAppMenu) and the show-mark
    // confirmation dialog.
    if let Some(layer) = menu::context_menu_layer(s, &t, dark, win_w, win_h) {
        root = root.child(layer);
    }
    if let Some(layer) = menu::confirm_show_mark_layer(s, &t, dark, win_w, win_h) {
        root = root.child(layer);
    }
    // Reconnect dialog over the library (Dart showReconnectDialog
    // from the expired status banner).
    if s.jf_adding
        && s.tab != ShellTab::Settings
        && s.jf_flow.as_ref().is_some_and(|f| f.reconnect.is_some())
    {
        let card_w = 520.0f32.min((win_w - 32.0).max(240.0));
        root = root.child(
            el().key("jf-reconnect-layer")
                .scrim_fade()
                .absolute(0.0, 0.0)
                .w_full()
                .h_full()
                .child(
                    el().key("jf-reconnect-scrim")
                        .absolute(0.0, 0.0)
                        .w_full()
                        .h_full()
                        .fill(rune::Color::BLACK.alpha(0.26))
                        .cursor(rune::Cursor::Default)
                        .on_press(|s: &mut State| s.close_jf_add()),
                )
                .child(
                    row().w_full().h_full().justify_center().items_center().padding(16.0).child(
                        col().key("jf-reconnect-dialog")
                            .w(card_w)
                            .padding(20.0)
                            .radius(16.0)
                            .fill(t.card)
                            .border(1.0, t.card_border)
                            .shadow(0.0, 8.0, rune::Color::BLACK.alpha(0.4))
                            .role("dialog")
                            .modal(true, |s: &mut State| s.close_jf_add())
                            .child(settings_party::jf_flow_view(s, &t, dark))
                            .pop_in(),
                    ),
                ),
        );
    }
    // Person surfaces (Dart overlays above the shell and the members
    // card): the hover-intent card, the pinned person card, the profile
    // card, then the full-size picture view.
    if let Some(card) = profile::hover_card(s, &t, dark) {
        root = root.child(card);
    }
    if let Some(popover) = profile::person_popover(s, &t, dark) {
        root = root.child(popover);
    }
    if let Some(layer) = profile::profile_card_layer(s, &t, dark, win_w, win_h) {
        root = root.child(layer);
    }
    if let Some(layer) = profile::picture_view_layer(s, &t, dark, win_w, win_h) {
        root = root.child(layer);
    }
    // The picture crop picker (Dart `CropPicker`): centred over a dim
    // scrim, above cards and the name prompt.
    if let Some(layer) = profile::picker_layer(s, &t, dark, win_w, win_h) {
        root = root.child(layer);
    }
    // The stacked toast cards, bottom-left (Dart `PartyToasts` in
    // app_shell's `_toasts`): over the full player they ride above
    // the bottom control bar while the transport shows.
    if let Some(column) = toasts::toast_column(s, &t, dark, win_w) {
        root = root.child(column);
    }
    window_corners(root, cx)
}

fn update_container(alert: bool, dark: bool) -> (rune::Color, rune::Color) {
    if dark {
        if alert {
            (argb(0xFF93000A), argb(0xFFFFDAD6))
        } else {
            (argb(0xFF4F378B), argb(0xFFEADDFF))
        }
    } else if alert {
        (argb(0xFFFFDAD6), argb(0xFF410002))
    } else {
        (argb(0xFFEADDFF), argb(0xFF21005D))
    }
}

fn problem_prompt(s: &State, t: &Theme, dark: bool, width: f32) -> El {
    let hint = if s.sync.is_some() {
        "Your note goes in the server’s session log, even when diagnostic sharing is off."
    } else {
        "Mark this moment in the local log."
    };
    let field = settings::text_field(
        "mark-problem-note", "What happened? (optional)", &s.problem_draft, false, t,
        |s| &mut s.problem_draft, State::submit_problem,
    ).max_len(starsync_core::constants::MAX_PROBLEM_NOTE_LENGTH as usize).autofocus();
    let card = col().key("mark-problem-card").role("dialog")
        .w((width - 32.).clamp(160., 380.)).padding(16.).gap(10.)
        .radius(16.).fill(t.card).border(0.5, t.separator)
        .modal(true, State::close_problem)
        .child(text("Mark a problem").font(rune::TextStyle::new(16., 600.)).color(t.text))
        .child(settings::muted_text(hint, t))
        .child(field)
        .child(row().w_full().gap(8.).items_center()
            .child(el().grow(1.))
            .child(text_button("mark-problem-cancel", "Cancel", t.text, |s, _| s.close_problem()))
            .child(filled_button("mark-problem-go", "Mark", t, dark, State::submit_problem)));
    el().key("mark-problem-layer").absolute(0., 0.).w_full().h_full().center()
        .child(el().absolute(0., 0.).w_full().h_full().fill(rune::Color::BLACK.alpha(0.4))
            .on_press(State::close_problem))
        .child(card)
}

fn text_button(key: &str, label: &str, color: rune::Color, press: impl Fn(&mut State, &mut rune::Tx) + 'static) -> El {
    leaf_ui::text_button(
        key,
        label,
        text(label.to_owned()).font(type_::LABEL).color(color),
        10.0,
        6.0,
        leaf_ui::ButtonStyle::new(8.0),
        press,
    )
}

fn filled_button(key: &str, label: &str, _t: &tok::Theme, dark: bool, press: impl Fn(&mut State, &mut rune::Tx) + 'static) -> El {
    leaf_ui::text_button(
        key,
        label,
        text(label.to_owned()).font(type_::LABEL).color(rune::Color::WHITE),
        14.0,
        8.0,
        leaf_ui::ButtonStyle::new(8.0).fill(primary(dark)),
        press,
    )
}

fn tonal_button(key: &str, label: &str, t: &tok::Theme, press: impl Fn(&mut State, &mut rune::Tx) + 'static) -> El {
    el().key(key.to_owned())
        .role("button")
        .label(label.to_owned())
        .focusable(true)
        .px(14.0)
        .py(8.0)
        .radius(8.0)
        .fill(t.control_track)
        .cursor(rune::Cursor::Pointer)
        .hover(interaction::HOVER)
        .pressable()
        .on_press(press)
        .child(text(label.to_owned()).font(type_::LABEL).color(t.text))
}

fn linear_progress(fraction: Option<f32>, color: rune::Color, track: rune::Color) -> El {
    let f = fraction.unwrap_or(0.35).clamp(0.0, 1.0);
    row().w_full().h(4.0).radius(2.0).fill(track).clip_rounded(2.0)
        .child(el().grow(f.max(0.0001)).h_full().fill(color).a11y_hidden())
        .child(el().grow((1.0 - f).max(0.0001)).h_full().a11y_hidden())
}

fn update_band_height(s: &State) -> f32 {
    let status = &s.updater.status;
    let Some(manifest) = status.manifest.as_ref() else {
        return 0.0;
    };
    if status.phase == UpdatePhase::Idle
        || s.fullscreen
        || (s.player_mode() == crate::state::PlayerMode::Full && s.update_watching_video())
    {
        return 0.0;
    }
    let second_line = match status.phase {
        UpdatePhase::Downloading | UpdatePhase::Applying | UpdatePhase::Restarting => false,
        UpdatePhase::Failed => status.error.as_ref().is_some_and(|e| !e.is_empty()),
        UpdatePhase::Available | UpdatePhase::Idle => {
            manifest.notes().told() || !manifest.notes.trim().is_empty()
        }
    };
    if second_line { 52.0 } else { 36.0 }
}

fn whats_new_preview(notes: &ReleaseNotes, lead: Option<&str>, color: rune::Color) -> El {
    let items = notes.preview(3);
    let mut line = String::new();
    if let Some(lead) = lead.filter(|lead| !lead.is_empty()) {
        line.push_str(lead);
        line.push_str("  ·  ");
    }
    for (index, (_, item)) in items.iter().enumerate() {
        if index > 0 {
            line.push_str("   ");
        }
        line.push_str(item);
    }
    row().key("whats-new-preview").w_full().gap(4.0).items_center()
        .child(crate::view::icons::icon_text(glyphs::SPARKLES, 13.0, color.alpha(0.85)))
        .child(
            text(line)
                .key("whats-new-preview-text")
                .min_w(0.0)
                .font(rune::TextStyle::new(12.0, 400.0))
                .color(color.alpha(0.85))
                .max_lines(1),
        )
}

/// The update band across the top of the window (Dart `UpdateBar`): the
/// offered version's title, highlights/notes preview, What's new, Later,
/// Update and restart / Retry, or download/install/restart progress.
/// `None` when idle or over the full player while a video is on.
fn update_band(s: &State, t: &tok::Theme, dark: bool) -> Option<El> {
    let status = &s.updater.status;
    let manifest = status.manifest.as_ref()?;
    if status.phase == UpdatePhase::Idle {
        return None;
    }
    if s.fullscreen
        || (s.player_mode() == crate::state::PlayerMode::Full && s.update_watching_video())
    {
        return None;
    }
    let required = manifest.is_required();
    let alert = required || status.phase == UpdatePhase::Failed;
    let (bg, fg) = update_container(alert, dark);
    let current = s.updater.current_version();
    let behind = if crate::update::is_dev_build(&current) {
        None
    } else {
        Some(format!("You are running {current}"))
    };
    let notes = manifest.notes();
    let told = notes.told();
    let mut preview = false;
    let title: String;
    let mut detail = String::new();
    match status.phase {
        UpdatePhase::Downloading => {
            title = format!(
                "Downloading Starsync RS {}… {}%",
                manifest.version,
                (status.progress.unwrap_or(0.0) * 100.0).round() as i32
            );
        }
        UpdatePhase::Applying => {
            title = format!("Installing Starsync RS {}…", manifest.version);
        }
        UpdatePhase::Restarting => {
            title = format!("Restarting into Starsync RS {}…", manifest.version);
        }
        UpdatePhase::Failed => {
            title = format!("Update to Starsync RS {} failed", manifest.version);
            detail = status.error.clone().unwrap_or_default();
        }
        UpdatePhase::Available | UpdatePhase::Idle => {
            if !status.can_install {
                title = format!(
                    "This copy of Starsync RS is older than the latest release ({})",
                    manifest.version
                );
                detail = "Download the new release and replace this folder by hand".to_owned();
            } else if required {
                title = format!(
                    "Starsync RS {} is required to join servers on it",
                    manifest.version
                );
                detail = manifest.notes.clone();
                preview = told;
            } else {
                title = if manifest.is_actions() {
                    format!("Unsigned GitHub Actions build {} is ready", manifest.version)
                } else {
                    format!("Starsync RS {} is ready", manifest.version)
                };
                detail = manifest.notes.clone();
                preview = told;
            }
            detail = [behind.as_deref().unwrap_or(""), detail.as_str()]
                .into_iter()
                .filter(|part| !part.is_empty())
                .collect::<Vec<_>>()
                .join(" · ");
        }
    }
    let busy = matches!(
        status.phase,
        UpdatePhase::Downloading | UpdatePhase::Applying | UpdatePhase::Restarting
    );
    let mut bar = row().key("update-bar").w_full().pl(16.0).pr(12.0).py(8.0).gap(12.0).items_center().fill(bg)
        .transition(Transition::opacity().combined(Transition::offset(0.0, -8.0)))
        .transition_motion(ease_tween(0.18), Curve::tween(0.12, Easing::EASE_IN));
    if busy {
        let pct = status
            .progress
            .map(|p| format!("{}", (p * 100.0).round() as i32))
            .unwrap_or_default();
        let mut ring = el().key("update-progress-ring").size(18.0, 18.0).radius(9.0)
            .fill(fg.alpha(0.22)).center();
        if let Some(p) = status.progress {
            ring = ring.child(text(pct).font(rune::TextStyle::new(7.0, 600.0)).color(fg));
        }
        bar = bar.child(ring);
    } else {
            bar = bar.child(crate::view::icons::icon_text(glyphs::CLOUD_DOWNLOAD, 20.0, fg));
    }
    let mut texts = col().grow(1.0).min_w(0.0).gap(2.0)
        .child(
            text(title)
                .key("update-title")
                .min_w(0.0)
                .font(rune::TextStyle::new(13.5, 600.0))
                .color(fg)
                .max_lines(1),
        );
    if preview {
        texts = texts.child(whats_new_preview(&notes, behind.as_deref(), fg));
    } else if !detail.is_empty() {
        texts = texts.child(
            text(detail)
                .key("update-detail")
                .min_w(0.0)
                .font(rune::TextStyle::new(12.0, 400.0))
                .color(fg.alpha(0.82))
                .max_lines(1),
        );
    }
    bar = bar.child(texts);
    if !busy {
        let mut actions = row().gap(4.0).items_center();
        if told || !manifest.notes.trim().is_empty() {
            let sorted = row().gap(4.0).items_center()
                .child(crate::view::icons::icon_text(crate::view::icons::glyphs::SPARKLES, 16.0, fg))
                .child(text("What's new").font(type_::LABEL).color(fg));
            actions = actions.child(
                el().key("update-whats-new")
                    .role("button")
                    .label("What's new".to_owned())
                    .focusable(true)
                    .px(8.0)
                    .py(6.0)
                    .radius(8.0)
                    .cursor(rune::Cursor::Pointer)
                    .hover(interaction::HOVER)
                    .pressable()
                    .on_press(|s: &mut State, _tx: &mut rune::Tx| s.open_whats_new_offer())
                    .child(sorted),
            );
        }
        if !required {
            actions = actions.child(text_button("update-later", "Later", fg, |s, _tx| {
                s.dismiss_update();
            }));
        }
        if status.can_install {
            actions = actions.child(filled_button(
                "update-install",
                if status.phase == UpdatePhase::Failed { "Retry" } else { "Update and restart" },
                t,
                dark,
                |s, _tx| s.install_update(),
            ));
        }
        bar = bar.child(actions);
    }
    Some(bar)
}

/// The Show-update dialog's card (Dart `UpdateBanner`): title, required
/// explanation, notes, then phase specific progress/error/actions.
fn update_dialog_card(s: &State, t: &tok::Theme, dark: bool) -> El {
    let status = &s.updater.status;
    let Some(manifest) = status.manifest.as_ref() else {
        return col().key("update-dialog").w(420.0).padding(8.0);
    };
    let required = manifest.is_required();
    let (card_bg, _) = if required { update_container(true, dark) } else { update_container(false, dark) };
    let banner_bg = if required { card_bg } else { t.card };
    let title = if required {
        format!("Required update: v{}", manifest.version)
    } else {
        format!("Update available: v{}", manifest.version)
    };
    let mut lines = col().w_full().gap(4.0)
        .child(text(title).key("update-banner-title").font(rune::TextStyle::new(14.0, 600.0)).color(t.text));
    if required {
        lines = lines.child(
            text("Servers on the new version use a newer protocol — this version cannot join them.")
                .font(rune::TextStyle::new(12.0, 400.0))
                .color(t.text)
                .wrap(),
        );
    }
    if !manifest.notes.trim().is_empty() {
        lines = lines.child(
            text(manifest.notes.clone())
                .key("update-banner-notes")
                .font(rune::TextStyle::new(12.0, 400.0))
                .color(t.text_secondary)
                .wrap(),
        );
    }
    lines = lines.child(el().h(4.0).a11y_hidden());
    let actions = |retry: bool| -> El {
        let mut row_el = row().w_full().justify_end().gap(8.0).items_center();
        if !required {
            row_el = row_el.child(text_button("update-banner-later", "Later", t.text, |s, _tx| {
                s.dismiss_update();
            }));
        }
        row_el = row_el.child(filled_button(
            "update-banner-install",
            if retry { "Retry" } else { "Update and restart" },
            t,
            dark,
            |s, _tx| s.install_update(),
        ));
        row_el
    };
    let body: Option<El> = match status.phase {
        UpdatePhase::Downloading => {
            let progress = status.progress.unwrap_or(0.0) as f32;
            Some(
                col().w_full().gap(4.0)
                    .child(linear_progress(Some(progress), primary(dark), t.control_track))
                    .child(text(format!(
                        "Downloading… {}%",
                        (status.progress.unwrap_or(0.0) * 100.0).round() as i32
                    )).font(rune::TextStyle::new(12.0, 400.0)).color(t.text)),
            )
        }
        UpdatePhase::Applying => Some(
            col().w_full().gap(4.0)
                .child(linear_progress(None, primary(dark), t.control_track))
                .child(text("Installing…").font(rune::TextStyle::new(12.0, 400.0)).color(t.text)),
        ),
        UpdatePhase::Restarting => Some(
            text("Restarting…").font(rune::TextStyle::new(12.0, 400.0)).color(t.text),
        ),
        UpdatePhase::Failed => Some(
            col().w_full().gap(8.0)
                .child(
                    text(format!("Update failed: {}", status.error.clone().unwrap_or_default()))
                        .font(rune::TextStyle::new(12.0, 400.0))
                        .color(t.text)
                        .wrap(),
                )
                .child(actions(true)),
        ),
        UpdatePhase::Available => {
            if !status.can_install {
                Some(
                    text("Not a packaged install — download the new release and replace this folder by hand.")
                        .font(rune::TextStyle::new(12.0, 400.0))
                        .color(t.text)
                        .wrap(),
                )
            } else {
                Some(actions(false))
            }
        }
        UpdatePhase::Idle => None,
    };
    if let Some(body) = body {
        lines = lines.child(body);
    }
    col().key("update-dialog")
        .w(420.0)
        .max_w(460.0)
        .padding(8.0)
        .radius(16.0)
        .fill(t.card)
        .border(1.0, t.card_border)
        .shadow(0.0, 8.0, rune::Color::BLACK.alpha(0.4))
        .role("dialog")
        .modal(true, |s: &mut State| s.close_update_dialog())
        .child(
            col().key("update-banner")
                .w_full()
                .padding(12.0)
                .gap(0.0)
                .radius(12.0)
                .fill(banner_bg)
                .child(lines),
        )
        .pop_in()
}

fn go_back_dialog(s: &State, t: &tok::Theme, _dark: bool) -> El {
    let Some(manifest) = s.updater.go_back_confirm.as_ref() else {
        return col().key("update-go-back-dialog").w(440.0);
    };
    let current = s.updater.current_version();
    col().key("update-go-back-dialog")
        .w(440.0)
        .max_w(520.0)
        .padding(24.0)
        .gap(14.0)
        .radius(20.0)
        .fill(t.card)
        .border(1.0, t.card_border)
        .shadow(0.0, 8.0, rune::Color::BLACK.alpha(0.4))
        .role("dialog")
        .modal(true, |s: &mut State| s.stay_on_test_build())
        .child(
            text(format!("Go back to stable {}?", manifest.version))
                .key("update-go-back-title")
                .font(rune::TextStyle::new(18.0, 600.0))
                .color(t.text)
                .wrap(),
        )
        .child(
            text(format!(
                "This is test build {current}, newer than the latest release. Going back installs {} and restarts the app. Or stay on this build: the next release newer than it is offered as usual.",
                manifest.version
            ))
            .key("update-go-back-message")
            .font(rune::TextStyle::new(13.0, 400.0))
            .color(t.text_secondary)
            .wrap(),
        )
        .child(
            row().w_full().justify_end().gap(8.0).items_center()
                .child(text_button(
                    "stay-on-test-build",
                    "Stay on this build",
                    t.text,
                    |s, _tx| s.stay_on_test_build(),
                ))
                .child(text_button(
                    "go-back-to-stable",
                    &format!("Go back to {}", manifest.version),
                    t.text,
                    |s, _tx| s.confirm_go_back(),
                )),
        )
        .pop_in()
}

fn change_color(kind: ChangeKind) -> rune::Color {
    match kind {
        ChangeKind::Added => argb(0xFF7EE0A6),
        ChangeKind::Changed => argb(0xFF8DB8FF),
        ChangeKind::Fixed => argb(0xFFFFC772),
    }
}

fn change_glyph(kind: ChangeKind) -> &'static str {
    match kind {
        ChangeKind::Added => glyphs::SPARKLES,
        ChangeKind::Changed => glyphs::REFRESH,
        ChangeKind::Fixed => glyphs::CHECK,
    }
}

fn change_item(kind: Option<ChangeKind>, item: &str, t: &tok::Theme) -> El {
    let (glyph, color, strong) = match kind {
        Some(kind) => (change_glyph(kind), change_color(kind), false),
        None => (glyphs::STAR, argb(0xFFD2B6FF), true),
    };
    row().w_full().py(4.0).gap(10.0).items_start()
        .child(
            el().size(16.0, 16.0).radius(8.0).fill(color.alpha(0.16)).center()
                .child(crate::view::icons::icon_text(glyph, 12.0, color)),
        )
        .child(
            text(item.to_owned())
                .w_full()
                .wrap()
                .font(rune::TextStyle::new(if strong { 14.0 } else { 13.5 }, if strong { 500.0 } else { 400.0 }).lh(19.0))
                .color(t.text),
        )
}

/// The What's new card (Dart `WhatsNewCard`): highlights first, then
/// "All changes (N)" unfolds the manifest's Added / Changed / Fixed
/// sections (or the whole short list at once). Notes-only manifests show
/// one paragraph.
fn whats_new_card(s: &State, t: &Theme, dark: bool, win_w: f32, win_h: f32) -> El {
    let notes = &s.whats_new_notes;
    let changes = notes.changes.as_ref();
    let highlights = &notes.highlights;
    let folded = notes.folded() && !s.whatsnew_all;
    let muted = t.text_secondary;
    let card_w = (win_w - 32.0).min(460.0).max(280.0);
    let card_max_h = (win_h - 64.0).min(620.0).max(240.0);
    let mut body = col().key("whats-new-list").w_full().min_h(0.0)
        .max_h((card_max_h - 170.0).max(120.0))
        .pl(18.0).pr(18.0).pt(14.0).pb(4.0)
        .scroll(rune::ScrollSpec { stick_bottom: false });
    if !highlights.is_empty() {
        for item in highlights {
            body = body.child(change_item(None, item, t));
        }
        body = body.child(el().h(10.0).a11y_hidden());
    }
    if let Some(changes) = changes {
        if folded {
            if highlights.is_empty() {
                for (kind, item) in changes.top(ReleaseNotes::FIRST_ITEMS) {
                    body = body.child(change_item(Some(kind), &item, t));
                }
            }
                    body = body.child(
                el().key("whats-new-all")
                    .role("button")
                    .label(format!("All changes ({})", changes.len()))
                    .focusable(true)
                    .px(0.0)
                    .py(6.0)
                    .radius(8.0)
                    .cursor(rune::Cursor::Pointer)
                    .hover(interaction::HOVER)
                    .pressable()
                    .on_press(|s: &mut State, _tx: &mut rune::Tx| s.toggle_whats_new_all())
                    .child(
                        row().gap(4.0).items_center()
                            .child(crate::view::icons::icon_text(glyphs::CHEVRON_DOWN, 18.0, muted))
                            .child(
                                text(format!("All changes ({})", changes.len()))
                                    .font(type_::LABEL)
                                    .color(muted),
                            ),
                    ),
            );
            body = body.child(el().h(6.0).a11y_hidden());
        } else {
            for kind in ChangeKind::ALL {
                let items = changes.of(kind);
                if items.is_empty() {
                    continue;
                }
                let color = change_color(kind);
                body = body.child(
                    row().w_full().key(format!("whats-new-{}", kind.name())).pt(4.0).pb(6.0).items_center()
                        .child(
                            row().gap(4.0).items_center().px(8.0).py(3.0).radius(999.0)
                                .fill(color.alpha(0.14))
                                .border(0.5, color.alpha(0.28))
                                .child(crate::view::icons::icon_text(change_glyph(kind), 14.0, color))
                                .child(text(kind.label().to_owned()).font(rune::TextStyle::new(12.0, 700.0)).color(color))
                                .child(text(items.len().to_string()).font(rune::TextStyle::new(11.5, 400.0)).color(color.alpha(0.7))),
                        ),
                );
                for item in items {
                    body = body.child(change_item(Some(kind), item, t));
                }
                body = body.child(el().h(10.0).a11y_hidden());
            }
        }
    } else if highlights.is_empty() {
        body = body.child(
            text(notes.notes.clone())
                .w_full()
                .wrap()
                .font(rune::TextStyle::new(13.5, 400.0).lh(19.5))
                .color(t.text),
        );
    }

    let mut card = col().key("whats-new-card")
        .w(card_w)
        .max_w(560.0)
        .max_h(card_max_h)
        .radius(16.0)
        .fill(t.card)
        .border(1.0, t.card_border)
        .shadow(0.0, 8.0, rune::Color::BLACK.alpha(0.4))
        .role("dialog")
        .modal(true, |s: &mut State| s.dismiss_whats_new())
        .child(
            row().w_full().pl(18.0).pr(8.0).pt(16.0).gap(12.0).items_start()
                .child(
                    el().size(40.0, 40.0).radius(12.0).fill(primary(dark)).center()
                        .child(crate::view::icons::icon_text(crate::view::icons::glyphs::SPARKLES, 22.0, rune::Color::WHITE)),
                )
                .child(
                    col().grow(1.0).min_w(0.0).gap(2.0)
                        .child(
                            text((s.whats_new_overline.clone().unwrap_or_else(|| "Starsync RS".to_owned())).to_uppercase())
                                .key("whats-new-overline")
                                .font(rune::TextStyle::new(10.5, 700.0))
                                .color(primary(dark)),
                        )
                        .child(
                            text(format!("What's new in {}", notes.version))
                                .key("whats-new-title")
                                .font(rune::TextStyle::new(18.0, 700.0))
                                .color(t.text),
                        ),
                )
                .child(
                    el().key("whats-new-close-x")
                        .role("button")
                        .label("Close".to_owned())
                        .focusable(true)
                        .px(8.0)
                        .py(6.0)
                        .radius(8.0)
                        .cursor(rune::Cursor::Pointer)
                        .hover(interaction::HOVER)
                        .pressable()
                        .on_press(|s: &mut State, _tx: &mut rune::Tx| s.dismiss_whats_new())
                        .child(crate::view::icons::icon_text(crate::view::icons::glyphs::CLOSE, 18.0, muted)),
                ),
        );
    if changes.is_some() && highlights.is_empty() && !notes.notes.trim().is_empty() {
        card = card.child(
            el().pl(18.0).pr(18.0).pt(10.0).child(
                text(notes.notes.clone())
                    .w_full()
                    .wrap()
                    .font(rune::TextStyle::new(13.0, 400.0).lh(18.0))
                    .color(muted),
            ),
        );
    }
    card = card
        .child(el().pt(12.0).w_full().child(el().h(1.0).w_full().fill(t.separator).a11y_hidden()))
        .child(body)
        .child(el().w_full().child(el().h(1.0).w_full().fill(t.separator).a11y_hidden()));
    let mut footer = row().w_full().justify_end().items_center().gap(8.0).pl(12.0).pr(12.0).py(10.0);
    if s.whatsnew_install {
        footer = footer
            .child(text_button("whats-new-close", "Close", t.text, |s, _tx| s.dismiss_whats_new()))
            .child(filled_button(
                "whats-new-install",
                "Update and restart",
                t,
                dark,
                |s, _tx| s.install_from_whats_new(),
            ));
    } else {
        footer = footer.child(tonal_button("whats-new-close", "Nice", t, |s, _tx| s.dismiss_whats_new()));
    }
    card.child(footer).pop_in()
}

/// The handoff card (Dart `HandoffCard`): icon + title/detail, then
/// the actions — Put it up first, unless others are watching
/// something, when Add to queue leads and Put it up says "now".
fn handoff_card(s: &State, t: &Theme, dark: bool) -> El {
    use crate::state::handoff::{HandoffItem, handoff_name};
    use crate::view::icons::{glyphs, icon_text};

    let prim = primary(dark);
    let alone = s
        .sync
        .as_ref()
        .map(|side| side.coord.member_count() <= 1)
        .unwrap_or(true);
    let queue = s.sync.is_some();
    let replaces = !alone
        && s.sync
            .as_ref()
            .and_then(|side| side.coord.last_state())
            .is_some_and(|st| st.media.is_some());
    let queue_first = queue && replaces && !alone;

    let button = |key: &str, label: &str, primary_btn: bool, press: fn(&mut State, &mut rune::Tx)| {
        el().key(key.to_owned())
            .role("button")
            .label(label.to_owned())
            .focusable(true)
            .px(12.0)
            .py(8.0)
            .radius(8.0)
            .fill(if primary_btn { prim } else { t.control_track })
            .cursor(rune::Cursor::Pointer)
            .hover(interaction::HOVER)
            .pressable()
            .on_press(press)
            .child(text(label.to_owned()).font(type_::LABEL).color(if primary_btn { rune::Color::WHITE } else { t.text }))
    };
    let put_up_label = if alone {
        "Play"
    } else if queue_first {
        "Put it up now"
    } else {
        "Put it up"
    };
    let put_up = button("handoff-put-up", put_up_label, !queue_first, |s: &mut State, _tx: &mut rune::Tx| {
        s.handoff_put_up();
    });
    let queue_btns: Vec<El> = if queue {
        let many = matches!(&s.handoff, Some(HandoffItem::Videos(v)) if v.len() > 1);
        vec![
            button(
                "handoff-queue",
                if many { "Add all to queue" } else { "Add to queue" },
                queue_first,
                |s: &mut State, tx: &mut rune::Tx| {
                    let now = tx.clock();
                    s.handoff_queue(false, now);
                },
            ),
            button(
                "handoff-play-next",
                if many { "Play all next" } else { "Play next" },
                false,
                |s: &mut State, tx: &mut rune::Tx| {
                    let now = tx.clock();
                    s.handoff_queue(true, now);
                },
            ),
        ]
    } else {
        Vec::new()
    };

    let (glyph, title, detail, buttons): (&str, String, String, Vec<El>) = match &s.handoff {
        Some(HandoffItem::Videos(paths)) => {
            let mut b: Vec<El> = Vec::new();
            if queue_first {
                b.extend(queue_btns);
                b.push(put_up);
            } else {
                b.push(put_up);
                b.extend(queue_btns);
            }
            b.push(button("handoff-add-folder", "Add its folder to Files", false, |s: &mut State, _tx: &mut rune::Tx| {
                s.handoff_add_folder();
            }));
            (
                glyphs::FILM,
                handoff_name(paths.first().map(|p| p.as_str()).unwrap_or("")),
                if paths.len() > 1 {
                    format!("and {} more · the first one goes up", paths.len() - 1)
                } else {
                    "A video on this computer".to_owned()
                },
                b,
            )
        }
        Some(HandoffItem::Folder(path)) => (
            glyphs::FOLDER,
            handoff_name(path),
            path.clone(),
            vec![button("handoff-add-folder", "Add to Files", true, |s: &mut State, _tx: &mut rune::Tx| {
                s.handoff_add_folder();
            })],
        ),
        Some(HandoffItem::Link(url)) => {
            let mut b: Vec<El> = Vec::new();
            if queue_first {
                b.extend(queue_btns);
                b.push(put_up);
            } else {
                b.push(put_up);
                b.extend(queue_btns);
            }
            b.push(button(
                "handoff-open-link",
                if alone { "Open in Link" } else { "Other ways…" },
                false,
                |s: &mut State, _tx: &mut rune::Tx| s.handoff_open_link(),
            ));
            (
                glyphs::LINK,
                url.clone(),
                if alone {
                    "Plays straight from the site".to_owned()
                } else {
                    "Through you · other ways on the Link page".to_owned()
                },
                b,
            )
        }
        None => (glyphs::FILM, String::new(), String::new(), Vec::new()),
    };

    let mut actions = row().key("handoff-actions").w_full().flex_wrap().gap(8.0);
    for b in buttons {
        actions = actions.child(b);
    }
    col().key("handoff-card")
        .w(380.0)
        .padding(18.0)
        .gap(14.0)
        .radius(18.0)
        .fill(t.card)
        .border(1.0, t.card_border)
        .shadow(0.0, 8.0, rune::Color::BLACK.alpha(0.4))
        .role("dialog")
        .modal(true, |s: &mut State| s.close_handoff())
        .child(
            row().w_full().gap(10.0).items_start()
                .child(icon_text(glyph, 20.0, prim))
                .child(
                    col().grow(1.0).min_w(0.0).gap(2.0)
                        .child(text(title).key("handoff-title").w_full().wrap().max_lines(2).font(rune::TextStyle::new(14.0, 600.0)).color(t.text))
                        .child(text(detail).key("handoff-detail").w_full().wrap().max_lines(2).font(rune::TextStyle::new(12.0, 400.0)).color(t.text_secondary)),
                ),
        )
        .child(actions)
        .pop_in()
}
