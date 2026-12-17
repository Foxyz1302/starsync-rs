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

use leaf_ui::toast_pill;
use rune::tok::{Theme, type_};
use rune::{Curve, Cx, Easing, El, Transition, col, el, row, text};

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
    // Flutter's InkWell/buttons show the pointing hand by default; the
    // pin's press_cursor gives every on_press element that cursor unless
    // it sets its own (disabled controls stay arrow).
    cx.press_cursor(rune::Cursor::Pointer);
    let dark = cx.system_dark();
    let t = theme(dark);
    let (win_w, win_h) = cx.window_size();
    let compact = win_w < STRIP_COMPACT_BELOW;
    let insets = cx.chrome_insets();

    // The tab body width (Dart `_playerLayer(area)`): the window minus
    // the chat dock only while chat is actually open. The details dock
    // does not reserve — the mini overlays it. The Library view gets
    // this actual body width so its card/grid/virtualization geometry
    // never lays out against the full window behind the chat panel.
    let body_w = (win_w - if s.chat_open && s.sync.is_some() { chat::CHAT_PANEL_WIDTH } else { 0.0 }).max(1.0);
    let mode = s.player_mode();
    let (body_key, body): (&str, El) = if mode == crate::state::PlayerMode::Full {
        ("player", session::session_view(s, cx, dark))
    } else {
        match s.tab {
            ShellTab::Library => ("library", library::library_view(s, dark, body_w)),
            ShellTab::Schedule => ("schedule", crate::schedule::view::board(s, dark)),
            ShellTab::Settings => ("settings", settings::settings_view(s, dark, win_w)),
        }
    };
    // Dart AppShell: `if (!_fullscreen) PartyStrip(...)`, and the
    // strip is the 60 pt band above the body — fullscreen hands the
    // whole window to the body (session_player fills it).
    let body_h = (win_h - if s.fullscreen { 0.0 } else { 60.0 }).max(1.0);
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
        body_row = body_row.child(mini_player::mini_player(s, dark, body_w, body_h));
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
    // Leave-server confirm (Dart `_confirmLeave`): mini Esc asks
    // first. The copy adapts Dart's own-server wording (this port
    // has no embedded server yet).
    if s.leave_confirm_open {
        root = root.child(
            el().key("leave-confirm-layer")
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
                                                .on_press(|s: &mut State| s.confirm_leave())
                                                .child(text("Leave".to_owned()).font(type_::LABEL).color(rune::Color::WHITE)),
                                        ),
                                ),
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
                .h((win_h - 76.0).max(200.0))
                .absolute(body_w - 408.0, 68.0)
                .child(details::details_panel(s, &t, dark, true)),
        );
    }
    // Join offer: floating top-centre card over the body.
    if let Some(offer) = join::offer_card(s, &t, dark, win_w) {
        let card_w = 560.0f32.min((win_w - 32.0).max(240.0));
        root = root.child(offer.absolute(((win_w - card_w) / 2.0).max(8.0), 72.0));
    }
    // Ctrl+V handoff card (Dart HandoffCard): what to do with the
    // pasted link/file; Esc or the scrim dismisses.
    if s.handoff.is_some() {
        root = root.child(
            el().key("handoff-layer")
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
    // the first start after an update (or from About). Dismissing
    // records the seen version.
    if s.whatsnew_open {
        root = root.child(
            el().key("whatsnew-layer")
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
                        .child(whats_new_card(s, &t, dark)),
                ),
        );
    }
    // First-join name prompt (Dart `askYourName`): a centred,
    // dimmed card over everything; OK saves + dials.
    if s.name_prompt_open {
        root = root.child(
            el().key("name-prompt-layer")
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
                        .child(library::link_menu_card(s, &t, dark, &menu_url)),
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
                            .child(settings_party::jf_flow_view(s, &t, dark)),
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

/// The What's-new card (Dart `WhatsNewCard`, minimal form): the
/// bundled notes for this version, Close records it seen. The
/// manifest highlights/changes sections are updater-deferred.
fn whats_new_card(s: &State, t: &Theme, dark: bool) -> El {
    let prim = primary(dark);
    let mut body = col().key("whatsnew-body").w_full().min_h(0.0).grow(1.0)
        .scroll(rune::ScrollSpec { stick_bottom: false });
    for line in State::whats_new_notes().lines() {
        let line = line.trim_end();
        if line.is_empty() || line == "# Starsync changelog" {
            continue;
        }
        if let Some(heading) = line.strip_prefix("## ") {
            body = body.child(
                text(heading.to_owned())
                    .key("whatsnew-version")
                    .w_full()
                    .font(rune::TextStyle::new(16.0, 700.0))
                    .color(t.text),
            );
        } else if let Some(heading) = line.strip_prefix("### ") {
            body = body.child(
                text(heading.to_owned())
                    .w_full()
                    .wrap()
                    .font(rune::TextStyle::new(14.0, 600.0))
                    .color(t.text),
            );
        } else if let Some(item) = line.strip_prefix("- ") {
            body = body.child(
                row().w_full().gap(8.0).items_start()
                    .child(crate::view::icons::icon_text(crate::view::icons::glyphs::STAR, 12.0, argb(0xFFD2B6FF)))
                    .child(
                        text(item.to_owned())
                            .w_full()
                            .wrap()
                            .font(rune::TextStyle::new(13.0, 400.0).lh(17.0))
                            .color(t.text),
                    ),
            );
        } else {
            body = body.child(
                text(line.to_owned())
                    .w_full()
                    .wrap()
                    .font(rune::TextStyle::new(13.0, 400.0).lh(17.0))
                    .color(t.text_secondary),
            );
        }
    }
    col().key("whatsnew-card")
        .w(520.0)
        .max_w(560.0)
        .h(520.0)
        .padding(20.0)
        .gap(12.0)
        .radius(18.0)
        .fill(t.card)
        .border(1.0, t.card_border)
        .shadow(0.0, 8.0, rune::Color::BLACK.alpha(0.4))
        .role("dialog")
        .modal(true, |s: &mut State| s.dismiss_whats_new())
        .child(text("Starsync").font(rune::TextStyle::new(11.0, 600.0)).color(t.text_secondary))
        .child(
            text(format!("What's new in {}", crate::sync::APP_VERSION))
                .key("whatsnew-title")
                .font(rune::TextStyle::new(20.0, 700.0))
                .color(t.text),
        )
        .child(body)
        .child(
            row().w_full().justify_end().child(
                el().key("whatsnew-close")
                    .role("button")
                    .label("Close".to_owned())
                    .focusable(true)
                    .px(16.0)
                    .py(8.0)
                    .radius(8.0)
                    .fill(prim)
                    .cursor(rune::Cursor::Pointer)
                    .hover(interaction::HOVER)
                    .on_press(|s: &mut State| s.dismiss_whats_new())
                    .child(text("Close").font(type_::LABEL).color(rune::Color::WHITE)),
            ),
        )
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
}
