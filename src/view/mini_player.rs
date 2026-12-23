//! The floating mini player (Dart `_playerLayer` mini +
//! `SessionPlayer._miniOverlay`, app_shell.dart:1070-1130,
//! session_player.dart:922-1040): a 384×216 box snapped to a
//! corner over the tab body, draggable by its picture (snapping to
//! the nearest corner on release), double-click or Expand to go
//! full, × to go out (`closed`) and close. Like Dart, the controls
//! reveal on hover over the mini player (paint-only hover group);
//! a thin progress line stays visible at rest.

use rune::tok::type_;
use rune::{Color, Drag, El, Phase, SurfaceFit, TextStyle, Tx, col, el, row, text};

use crate::state::{State, MINI_H, MINI_MARGIN, MINI_W};
use crate::view::icons::{glyphs, icon_text};
use crate::view::interaction as ix;
use crate::view::{argb, primary};

fn mini_button(key: &'static str, glyph: &'static str, label: &str, accent: bool, dark: bool, press: fn(&mut State, &mut Tx)) -> El {
    let fg = if accent { Color::WHITE } else { Color::WHITE };
    // .center(): the glyph box centres in the 38pt button (parity-1
    // owner crop: the mini play glyph sat top-pinned — this button
    // never had the .center() its full-player twin has).
    let hover_fill = if accent {
        ix::lerp_color(primary(dark), Color::WHITE, 0.18)
    } else {
        ix::MIN_HOVER
    };
    el().key(key)
        .role("button")
        .label(label.to_owned())
        .focusable(true)
        .size(38.0, 38.0)
        .radius(if accent { 19.0 } else { 10.0 })
        .fill(if accent { primary(dark) } else { Color::TRANSPARENT })
        .hover_fill(hover_fill)
        .hover_motion(ix::motion_120(), ix::motion_120())
        .cursor(rune::Cursor::Pointer)
        .scale(0.8)
        .center()
        .press(ix::PRESS).press_motion(ix::press_down(), ix::press_up())
        .on_press(press)
        .child(icon_text(glyph, if accent { 26.0 } else { 22.0 }, fg).key(format!("{key}-icon")))
}

/// The mini player over a body of `body_w`×`body_h` (the tab area,
/// chat panel excluded by the caller).
pub(crate) fn mini_player(s: &State, dark: bool, body_w: f32, body_h: f32, body_top: f32) -> El {
    let w = MINI_W.min(body_w.max(0.0));
    let h = MINI_H.min(body_h.max(0.0));
    // Dart: `_drag ?? _cornerPos(...)` — the stored drag position
    // only holds during a live pan; resting, the mini re-snaps to
    // its corner in the current body-minus-chat area.
    let (x, y) = if s.mini_dragging {
        s.mini_pos.unwrap_or_else(|| s.mini_snapped_pos(body_w, body_h))
    } else {
        s.mini_draw_pos(body_w, body_h)
    };
    let t = crate::view::theme(dark);

    let media: El = match &s.session {
        Some(session) if session.has_frame() => {
            if let Some(surface) = session.surface() {
                el().key("mini-video").w_full().h_full().native_surface(surface, SurfaceFit::Fit)
            } else if let Some(pixels) = session.pixels() {
                el().key("mini-video").w_full().h_full().pixels_fit(pixels, SurfaceFit::Fit)
            } else {
                el().w_full().h_full().center().child(text("loading…").font(type_::LABEL).color(t.text_secondary))
            }
        }
        _ => match s.now_playing() {
            Some(now) => crate::view::session::start_backdrop(
                s,
                &now.banner_hash,
                &now.poster_hash,
                "mini-backdrop",
                w.min(h) * 1.2,
            ),
            None => el().w_full().h_full().center().child(
                text(if s.local_play.is_some() { "loading…" } else { "nothing playing" })
                    .font(type_::LABEL)
                    .color(t.text_secondary),
            ),
        },
    };

    let title = s
        .now_playing()
        .map(|np| match &np.episode {
            Some(ep) => format!("{} · {ep}", np.title),
            None => np.title.clone(),
        })
        .unwrap_or_default();
    let pos = s.display_position();
    let dur = s.effective_duration();
    let time_label = format!(
        "{} / {}",
        starsync_core::format_clock(pos),
        starsync_core::format_clock(dur)
    );
    let frac = if dur > 0.0 { (pos / dur).clamp(0.0, 1.0) as f32 } else { 0.0 };
    let cached_frac = if dur > 0.0 {
        ((pos + s.buffered.max(0.0)) / dur).clamp(0.0, 1.0) as f32
    } else {
        0.0
    }
    .max(frac);

    let is_out = s.self_is_out();
    let mut out_el: Option<El> = None;
    let mut overlay = col().key("mini-overlay").w_full().h_full().group_opacity(0.0, 1.0);
    // Dart `_miniOverlay` scrim: top/bottom darkening behind the hover
    // chrome, transparent through the middle so the picture stays clear.
    overlay = overlay.child(
        el().key("mini-scrim")
            .absolute(0.0, 0.0)
            .w_full()
            .h_full()
            .a11y_hidden()
            .linear_gradient(
                std::f32::consts::PI,
                [
                    (0.0, Color::BLACK.alpha(0.6)),
                    (0.35, Color::TRANSPARENT),
                    (0.55, Color::TRANSPARENT),
                    (1.0, Color::BLACK.alpha(0.8)),
                ],
            ),
    );
    overlay = overlay.child(
        row().w_full().pl(12.0).pr(6.0).pt(6.0).items_start().gap(4.0)
            .child(
                text(title)
                    .key("mini-title")
                    .truncate()
                    .min_w(0.0)
                    .font(TextStyle::new(13.0, 600.0))
                    .color(Color::WHITE)
                    .grow(1.0),
            )
            .child(
                mini_button("mini-expand", glyphs::MAXIMIZE, "Expand", false, dark, |s: &mut State, _tx: &mut Tx| {
                    s.expand_player();
                })
                .help("Expand")
                .help_above()
                .help_delay(0.3),
            )
            .child(
                mini_button("mini-close", glyphs::CLOSE, "Out (stay in the server)", false, dark, |s: &mut State, _tx: &mut Tx| {
                    s.close_player();
                })
                .help("Out (stay in the server)")
                .help_above()
                .help_delay(0.3),
            ),
    );
    overlay = overlay.child(el().grow(1.0).a11y_hidden());
    if is_out {
        // Dart mini shows the compact OutCard centred over the
        // picture (its hover bar keeps the title).
        if let Some(card) = crate::view::session::out_card(s, dark, true) {
            out_el = Some(
                row().absolute(0.0, (h * 0.5 - 40.0).max(18.0))
                    .w_full().justify_center().child(card),
            );
        }
    }
    overlay = overlay.child(
        row().w_full().pl(8.0).pr(12.0).pb(2.0).items_center().gap(8.0)
            .child(
                mini_button(
                    "mini-play",
                    if s.paused { glyphs::PLAY } else { glyphs::PAUSE },
                    "Play / pause",
                    true,
                    dark,
                    |s: &mut State, _tx: &mut Tx| s.toggle_play_group(),
                )
                .help(crate::view::session::play_tooltip(s))
                .help_above()
                .help_delay(0.3),
            )
            .child(
                // Box-centred on the play button's centre line: the
                // text box spans the 38pt button height with its line
                // centred inside (align_y is text-line alignment at
                // the pin), so glyphs ride the button's cy, not the
                // row's packing.
                text(time_label)
                    .key("mini-time")
                    .h(38.0)
                    .align_y(rune::Align::Center)
                    .font(TextStyle::new(12.0, 400.0))
                    .color(Color::WHITE.alpha(0.7)),
            ),
    );
    // The seek line (Dart `_MiniSeekBar`): a 4 px bar at the bottom
    // edge while hovered (8 pt padding above it in Flutter; the 16 pt
    // drag box keeps a generous hit area), with the cached part and
    // track shown; drag to seek for everyone.
    overlay = overlay.child(
        row().key("mini-seek")
            .role("slider")
            .label("Seek".to_owned())
            .range_value(pos, 0.0, dur.max(0.01))
            .focusable(true)
            .keyboard_focus_only()
            .cursor(rune::Cursor::Pointer)
            .w_full()
            .h(16.0)
            .items_end()
            .on_drag(move |s: &mut State, drag: &mut Drag, tx: &mut Tx| {
                if !drag.cancelled() && drag.w > 0.0 && s.effective_duration() > 0.0 {
                    let target = f64::from((drag.x / drag.w).clamp(0.0, 1.0)) * s.effective_duration();
                    if matches!(drag.phase, Phase::Down) { s.seek_origin = s.position; }
                    s.scrub_to(target, tx.scale());
                    if matches!(drag.phase, Phase::Up) {
                        s.local_seek_notice(s.seek_origin, target, crate::state::seek_notice::Kind::Absolute);
                    }
                }
            })
            .child(
                row().key("mini-seek-track").w_full().h(3.0).fill(Color::WHITE.alpha(0.18)).a11y_hidden()
                    .child(el().grow(frac.max(0.0001)).h_full().fill(primary(dark)))
                    .child(
                        el().grow((cached_frac - frac).max(0.0001)).h_full()
                            .fill(Color::WHITE.alpha(0.3)),
                    )
                    .child(el().grow((1.0 - cached_frac).max(0.0001)).h_full()),
            ),
    );

    // Rest-state played fill only (Flutter's thin _MiniSeekBar has no
    // track/cached part). It stays visible under the hover bar so the
    // played purple never fades or composites twice while the overlay
    // crossfades; the hover bar shares its 3 px height so nothing jumps.
    let thin_bar = row().key("mini-thin-bar")
        .absolute(0.0, (h - 3.0).max(0.0)).w(w).h(3.0)
        .a11y_hidden()
        .child(el().w((w * frac).max(0.001)).h_full().fill(primary(dark)));
    let mut root = el().key("mini-player")
        .absolute(x, y)
        .size(w, h)
        .radius(14.0)
        .clip_rounded(14.0)
        .fill(Color::BLACK)
        .shadow(8.0, 24.0, Color::BLACK.alpha(0.5))
        .hover_group()
        .hover_motion(ix::motion_160(), ix::motion_160())
        .on_layout_tx(crate::view::session::report_video_layout)
        .on_drag(move |s: &mut State, drag: &mut Drag, tx: &mut Tx| {
            match drag.phase {
                Phase::Down => s.mini_drag_down(drag.x, drag.y),
                Phase::Move => {
                    let [wx, wy] = drag.window_point();
                    s.mini_drag_move(wx, wy - body_top, body_w, body_h);
                }
                Phase::Up => {
                    if !drag.cancelled() && drag.clicks >= 2 {
                        s.expand_player();
                    } else {
                        s.mini_drag_end(body_w, body_h, tx.clock());
                    }
                }
            }
        })
        .transition(
            rune::Transition::opacity().combined(rune::Transition::scale(0.97)),
        )
        .transition_motion(crate::view::ease_tween(0.32), rune::Curve::tween(0.32, rune::Easing::EASE_IN))
        .child(media)
        .child(thin_bar)
        .child(overlay.absolute(0.0, 0.0));
    if let Some(out_el) = out_el {
        root = root.child(out_el);
    }
    root
}
