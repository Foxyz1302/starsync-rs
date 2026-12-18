//! The area-selection overlay over a frozen frame (Dart
//! `screenshot/shot_overlay.dart`): the grabbed frame fitted whole
//! in the player (black bars), a drag draws the rectangle dimming
//! everything outside it, the crop's pixel size rides under the
//! selection, and the top pill switches the subtitles (T) or
//! cancels (Esc). The video keeps playing underneath for everyone;
//! Dart's small live PiP corner is not drawn here (flagged — one
//! surface painted twice, and the brief's core is the selection).

use rune::{Color, Drag, El, Phase, PointerButton, Tx, el, row, text};
use rune::tok::type_;

use crate::state::State;
use crate::state::screenshots::{RectF, picture_rect};
use crate::view::argb;
use crate::view::interaction::PressFeedback;
use crate::view::icons::{glyphs, icon_text};

fn key_cap(label: &str) -> El {
    el().px(5.0)
        .py(1.0)
        .radius(5.0)
        .border(0.5, Color::WHITE.alpha(0.5))
        .child(text(label.to_owned()).font(rune::TextStyle::new(11.0, 600.0)).color(Color::WHITE))
}

fn tool_button(key: &'static str, glyph: &'static str, label: String, cap: &str, selected: bool, enabled: bool, press: fn(&mut State, &mut Tx)) -> El {
    let fg = if enabled { Color::WHITE } else { Color::WHITE.alpha(0.38) };
    let mut b = el().key(key)
        .role("button")
        .label(label.clone())
        .focusable(true)
        .px(10.0)
        .py(6.0)
        .radius(999.0);
    if enabled {
        b = b.cursor(rune::Cursor::Pointer).hover(crate::view::interaction::HOVER).pressable().on_press(press);
    } else {
        b = b.cursor(rune::Cursor::Default);
    }
    b = b.child(
        row().items_center().gap(6.0)
            .child(icon_text(glyph, 18.0, fg))
            .child(text(label).font(rune::TextStyle::new(13.0, 600.0)).color(fg))
            .child(key_cap(cap)),
    );
    if selected {
        b = b.fill(Color::WHITE.alpha(0.16));
    }
    b
}

/// The overlay over the video area (`vw`×`vh`); the frame element's
/// layout records the picture rect the gestures clamp to.
pub(crate) fn shot_overlay(s: &State, vw: f32, vh: f32) -> Option<El> {
    let overlay = s.shot.as_ref()?;
    let frame = overlay.shown_frame();
    let pic = picture_rect(vw, vh, frame.width, frame.height);
    let sel = overlay.selection();
    let crop = overlay.live_crop();

    let stack = el().key("shot-frame-box")
        .absolute(pic.x, pic.y)
        .size(pic.width, pic.height)
        .on_layout(|s: &mut State, r: [f32; 4]| {
            if let Some(o) = &mut s.shot {
                o.picture = Some(RectF { x: r[0], y: r[1], width: r[2], height: r[3] });
            }
        })
        .child(
            el().w_full()
                .h_full()
                .pixels_fit(overlay.shown_pixels(), rune::SurfaceFit::Fill)
                .a11y_hidden(),
        );

    let mut root = el().key("shot-area")
        .absolute(0.0, 0.0)
        .w_full()
        .h_full()
        .fill(Color::BLACK)
        .transition(rune::Transition::opacity())
        .transition_motion(crate::view::ease_tween(0.14), rune::Curve::tween(0.12, rune::Easing::EASE_IN))
        .cursor(rune::Cursor::Crosshair)
        .pointer_buttons([PointerButton::Secondary])
        .on_drag(move |s: &mut State, drag: &mut Drag, tx: &mut Tx| {
            let secondary = tx.button() == PointerButton::Secondary;
            match drag.phase {
                Phase::Down => s.shot_pointer_down(drag.x, drag.y, secondary),
                Phase::Move => s.shot_pointer_move(drag.x, drag.y, secondary),
                Phase::Up => {
                    if drag.cancelled() {
                        // Esc mid-drag: drop the rectangle (Dart).
                        if drag.escaped() {
                            s.shot_escape();
                        }
                    } else {
                        s.shot_pointer_up(drag.x, drag.y, tx);
                    }
                }
            }
        })
        .child(stack);

    // The mask: lightly dimmed before there is a selection, then
    // everything but the rectangle (0x8C000000) with a white edge.
    match (sel, crop) {
        (Some(sel), Some(crop)) => {
            let crop = crop;
            let dim = argb(0x8C000000);
            let parts: [(f32, f32, f32, f32); 4] = [
                (0.0, 0.0, vw, sel.y.max(0.0)),
                (0.0, sel.bottom(), vw, (vh - sel.bottom()).max(0.0)),
                (0.0, sel.y, sel.x.max(0.0), sel.height),
                (sel.right(), sel.y, (vw - sel.right()).max(0.0), sel.height),
            ];
            for (i, (x, y, w, h)) in parts.into_iter().enumerate() {
                if w > 0.0 && h > 0.0 {
                    root = root.child(el().key(format!("shot-mask-{i}")).absolute(x, y).size(w, h).fill(dim).a11y_hidden());
                }
            }
            root = root.child(
                el().key("shot-selection")
                    .absolute(sel.x, sel.y)
                    .size(sel.width, sel.height)
                    .border(1.0, Color::WHITE)
                    .a11y_hidden(),
            );
            {
                let below = sel.bottom() + 30.0 < vh;
                let label_y = if below { sel.bottom() + 6.0 } else { (vh - sel.bottom() - 30.0).max(4.0) };
                let label_x = (sel.right() - 64.0).clamp(4.0, (vw - 72.0).max(4.0));
                root = root.child(
                    el().key("shot-size")
                        .absolute(label_x, label_y)
                        .px(7.0)
                        .py(3.0)
                        .radius(6.0)
                        .fill(argb(0xCC000000))
                        .a11y_hidden()
                        .child(
                            text(format!("{} × {}", crop.width, crop.height))
                                .font(rune::TextStyle::new(12.0, 400.0))
                                .color(Color::WHITE),
                        ),
                );
            }
        }
        _ => {
            root = root.child(
                el().key("shot-dim")
                    .absolute(0.0, 0.0)
                    .w_full()
                    .h_full()
                    .fill(argb(0x33000000))
                    .a11y_hidden(),
            );
        }
    }

    // The bar: subtitles switch, the hint, cancel. Glass pill,
    // centred at the top (shot_overlay.dart:285-318).
    let has_subs = overlay.has_subs();
    let subs_on = overlay.subtitles_on;
    let subs_label = if has_subs {
        if subs_on { "Subtitles on" } else { "Subtitles off" }
    } else {
        "No subtitles"
    };
    let toolbar = el().key("shot-toolbar")
        .px(6.0)
        .py(4.0)
        .radius(999.0)
        .fill(argb(0x80000000))
        .border(0.5, Color::WHITE.alpha(0.12))
        .child(
            row().items_center().gap(10.0)
                .child(tool_button(
                    "shot-subtitles",
                    if subs_on && has_subs { glyphs::CAPTIONS } else { glyphs::CAPTIONS },
                    subs_label.to_owned(),
                    "T",
                    subs_on && has_subs,
                    has_subs,
                    |s: &mut State, _tx: &mut Tx| s.shot_toggle_subs(),
                ))
                .child(
                    text("Drag to select · click for the whole frame".to_owned())
                        .font(type_::BODY)
                        .color(Color::WHITE.alpha(0.7)),
                )
                .child(tool_button(
                    "shot-cancel",
                    glyphs::CLOSE,
                    "Cancel".to_owned(),
                    "Esc",
                    false,
                    true,
                    |s: &mut State, _tx: &mut Tx| s.shot_cancel(),
                )),
        );
    root = root.child(
        row().key("shot-toolbar-row")
            .absolute(0.0, 16.0)
            .w_full()
            .justify_center()
            .child(toolbar),
    );
    Some(root)
}
