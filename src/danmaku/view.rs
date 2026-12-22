use super::{DanmakuStyle, DanmakuStyleLimits, Line, PREVIEW_HEIGHT, State};
use crate::view::chat::text_on;
use crate::view::icons::{glyphs, icon_text};
use crate::view::interaction as ix;
use crate::view::interaction::PressFeedback;
use crate::view::{argb, ease_tween, primary};
use leaf_ui::fade_in_image;
use rune::shape::Gradient;
use rune::tok;
use rune::{
    Align, Color, Drag, El, Phase, Shape, TextStyle, Transition, Tx, canvas_with, col, el, row,
    text,
};

type LookSetter = fn(&mut State, f64, &mut Tx);

fn snap(value: f64, min: f64, max: f64, step: f64) -> f64 {
    let snapped = if step > 0.0 {
        (value / step).round() * step
    } else {
        value
    };
    let clamped = snapped.clamp(min, max);
    (clamped * 1000.0).round() / 1000.0
}

fn circle_points(cx: f32, cy: f32, r: f32) -> Vec<[f32; 2]> {
    const SEGMENTS: usize = 32;
    (0..SEGMENTS)
        .map(|i| {
            let angle = i as f32 / SEGMENTS as f32 * std::f32::consts::TAU;
            [cx + angle.cos() * r, cy + angle.sin() * r]
        })
        .collect()
}

fn stand_in_shape(size: [f32; 2], clock: f32) -> Shape {
    let (w, h) = (size[0].max(1.0), size[1].max(1.0));
    let t = clock / 60.0 * std::f32::consts::TAU;
    let backdrop = Gradient::linear(
        [0.0, 0.0],
        [0.0, h],
        [
            (0.0, argb(0xFF0B1030)),
            (0.45, argb(0xFF2A1B4A)),
            (0.72, argb(0xFF5A2F4F)),
            (1.0, argb(0xFF14141C)),
        ],
    );
    let mut shape = Shape::new().rect_gradient([0.0, 0.0, w, h], backdrop);
    for (color, speed, phase, radius) in [
        (argb(0xFFFF7A59), 0.9f32, 0.0f32, 0.42f32),
        (argb(0xFF7C5CFF), 1.3, 1.7, 0.5),
        (argb(0xFF2EC5CE), 0.7, 3.1, 0.38),
        (argb(0xFFFFC857), 1.1, 4.4, 0.3),
        (argb(0xFFE85D9E), 0.5, 5.2, 0.45),
    ] {
        let cx = w * (0.5 + 0.38 * (t * speed + phase).sin());
        let cy = h * (0.5 + 0.32 * (t * speed * 0.8 + phase * 1.3).cos());
        let r = w.min(h) * radius;
        let blob = Gradient::radial(
            [cx, cy],
            r,
            [(0.0, color.alpha(0.55)), (1.0, color.alpha(0.0))],
        );
        shape = shape.rounded_rect_gradient([cx - r, cy - r, 2.0 * r, 2.0 * r], r, blob);
    }
    let horizon = h * 0.68;
    shape = shape
        .rect([0.0, horizon, w, h - horizon], argb(0xCC0D0D14))
        .line(
            [0.0, horizon],
            [w, horizon],
            1.5,
            rune::LineCap::Butt,
            argb(0x88FFD7A8),
        );
    let mut seed = 0x9E37u32;
    let mut next = move || {
        seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
        (seed >> 8) as f32 / 16_777_216.0
    };
    for i in 0..90 {
        let x = next() * w;
        let y = next() * horizon;
        let radius = 0.6 + next() * 1.2;
        let twinkle = 0.4 + 0.6 * (0.5 + 0.5 * (t * 8.0 + i as f32).sin());
        shape = shape.rounded_rect(
            [x - radius, y - radius, 2.0 * radius, 2.0 * radius],
            radius,
            Color::WHITE.alpha(0.5 * twinkle),
        );
    }
    shape
}

fn line_el(
    s: &State,
    key: String,
    l: &Line,
    style: &DanmakuStyle,
    font: f32,
    x: f32,
    y: f32,
    accent: Color,
) -> El {
    let line_h = font * 1.2;
    let base = TextStyle::new(font, style.weight as f32)
        .lh(line_h)
        .tracking(0.2);
    let name_style = TextStyle::new(font, style.name_weight())
        .lh(line_h)
        .tracking(0.2);
    let stroke_color = Color::BLACK.alpha(0.902);
    let stroke = |e: El| {
        if style.outline > 0.0 {
            e.text_stroke(style.outline as f32, stroke_color)
        } else {
            e
        }
    };
    let mut line = row().h(line_h).items_center();
    if style.avatars && !l.prefix.is_empty() {
        let av_size = font * 1.15;
        let radius = if s.settings.avatar_circle {
            av_size / 2.0
        } else {
            av_size * 0.22
        };
        let initial = l
            .prefix
            .trim_start()
            .chars()
            .next()
            .map(|c| c.to_uppercase().collect::<String>())
            .unwrap_or_else(|| "?".to_owned());
        let mut avatar = el().size(av_size, av_size).radius(radius).fill(l.tint)
            .child(
                el().absolute(0.0, 0.0).size(av_size, av_size).center().a11y_hidden()
                    .child(
                        text(initial)
                            .font(TextStyle::new(av_size * 0.42, 400.0))
                            .color(text_on(l.tint)),
                    ),
            );
        let image = if l.own {
            s.own_avatar()
        } else {
            l.avatar
                .as_deref()
                .and_then(|hash| s.member_avatar(hash))
        };
        if let Some(image) = image {
            avatar = avatar.child(
                fade_in_image(image, format!("danmaku-avatar-{}", l.prefix), rune::SurfaceFit::Fill)
                    .radius(radius)
                    .clip_rounded(radius),
            );
        }
        line = line
            .child(avatar.a11y_hidden())
            .child(el().w(font * 0.3).a11y_hidden());
    }
    if !l.prefix.is_empty() {
        line = line.child(stroke(
            text(l.prefix.clone()).font(name_style).color(l.tint),
        ));
    }
    let body_color = if l.starting { accent } else { Color::WHITE };
    line = line.child(stroke(
        text(l.body.clone()).font(base).color(body_color),
    ));
    let mut wrapper = el().key(key).absolute(x, y);
    if l.own && style.highlight_own {
        let pad = font * 0.4;
        wrapper = wrapper.child(
            el().px(pad)
                .radius(999.0)
                .fill(accent.alpha(0.14))
                .border(1.2, accent.alpha(0.85))
                .child(line),
        );
    } else {
        wrapper = wrapper.child(line);
    }
    wrapper
}

pub(crate) fn view(s: &State, dark: bool) -> Option<El> {
    let o = &s.danmaku;
    if !s.flies() || o.lanes.flights.is_empty() {
        return None;
    }
    let style = &o.style;
    let font = style.font_size_for(o.size.1);
    let lane_h = style.lane_height_for(o.size.1);
    let line_h = font * 1.2;
    let accent = primary(dark);
    let mut layer = el()
        .key("danmaku")
        .absolute(0.0, 0.0)
        .w_full()
        .h_full()
        .clip_rounded(0.0)
        .opacity(style.opacity.clamp(0.0, 1.0) as f32)
        .a11y_hidden();
    let top = style.band_top as f32 * o.size.1;
    for f in &o.lanes.flights {
        let y = top + f.lane as f32 * lane_h + (lane_h - line_h) / 2.0;
        let x = f.x(s.ui_clock as f32, o.size.0);
        layer = layer.child(line_el(
            s,
            format!("danmaku-{}", f.key),
            &f.item,
            style,
            font,
            x,
            y,
            accent,
        ));
    }
    Some(layer)
}

fn preview_strip(s: &State, t: &tok::Theme, dark: bool, style: &DanmakuStyle) -> El {
    let p = &s.danmaku.preview;
    let height = PREVIEW_HEIGHT;
    let (w, h) = if p.size.0 > 0.0 && p.size.1 > 0.0 {
        p.size
    } else {
        (640.0, height)
    };
    let accent = primary(dark);
    let clock = p.clock;
    let mut strip = el()
        .key("danmaku-preview-strip")
        .w_full()
        .h(height)
        .radius(12.0)
        .clip_rounded(12.0)
        .fill(argb(0xFF0B1030))
        .on_layout_tx(|s: &mut State, r: [f32; 4], _tx: &mut Tx| {
            if r[2] > 0.0
                && r[3] > 0.0
                && (s.danmaku.preview.size.0 != r[2] || s.danmaku.preview.size.1 != r[3])
            {
                s.danmaku.preview.size = (r[2], r[3]);
            }
        });
    strip = strip.child(
        canvas_with(move |size, _| stand_in_shape(size, clock))
            .key("danmaku-standin")
            .absolute(0.0, 0.0)
            .w_full()
            .h_full()
            .a11y_hidden(),
    );
    let dialogue = (h * 0.05).clamp(12.0, 52.0);
    strip = strip.child(
        el().key("danmaku-mock-top")
            .absolute(0.0, h * 0.035)
            .w_full()
            .a11y_hidden()
            .child(
                text("TOP SIGN · 第3新東京市".to_owned())
                    .w_full()
                    .align(Align::Center)
                    .font(TextStyle::new(dialogue * 0.85, 800.0))
                    .color(argb(0xFFFFE14D))
                    .text_stroke(dialogue * 0.14 / 2.0, argb(0xFF1A1206)),
            ),
    );
    strip = strip.child(
        el().key("danmaku-mock-bottom")
            .absolute(0.0, h - h * 0.05 - dialogue * 1.15 * 2.0)
            .w_full()
            .a11y_hidden()
            .child(
                text("I told you the controls would cover this line.\nThey never do now — or do they?".to_owned())
                    .w_full()
                    .align(Align::Center)
                    .font(TextStyle::new(dialogue, 500.0).lh(dialogue * 1.15))
                    .color(Color::WHITE)
                    .text_stroke(dialogue * 0.12 / 2.0, argb(0xFF1A1206)),
            ),
    );
    let font = style.font_size_for(h);
    let lane_h = style.lane_height_for(h);
    let line_h = font * 1.2;
    let top = style.band_top as f32 * h;
    let mut lines = el()
        .key("danmaku-preview-lines")
        .absolute(0.0, 0.0)
        .w_full()
        .h_full()
        .opacity(style.opacity.clamp(0.0, 1.0) as f32)
        .a11y_hidden();
    for f in &p.lanes.flights {
        let y = top + f.lane as f32 * lane_h + (lane_h - line_h) / 2.0;
        let x = f.x(s.ui_clock as f32, w);
        lines = lines.child(line_el(
            s,
            format!("danmaku-preview-{}", f.key),
            &f.item,
            &style,
            font,
            x,
            y,
            accent,
        ));
    }
    strip = strip.child(lines);
    let playing = p.playing;
    let button = el()
        .key("danmaku-preview-play")
        .role("button")
        .label("Play preview".to_owned())
        .focusable(!playing)
        .px(20.0)
        .py(10.0)
        .radius(999.0)
        .fill(t.card)
        .border(1.0, t.card_border)
        .cursor(if playing {
            rune::Cursor::Default
        } else {
            rune::Cursor::Pointer
        })
        .hover(ix::HOVER)
        .press(if playing { Color::TRANSPARENT } else { ix::PRESS })
        .press_motion(ix::press_down(), ix::press_up())
        .on_press(|s: &mut State, tx: &mut Tx| {
            if !s.danmaku.preview.playing {
                s.play_danmaku_preview(tx);
            }
        })
        .child(
            row()
                .items_center()
                .gap(8.0)
                .child(icon_text(glyphs::PLAY, 18.0, t.text))
                .child(
                    text("Play preview".to_owned())
                        .font(TextStyle::new(14.0, 500.0))
                        .color(t.text),
                ),
        );
    strip.child(
        el().key("danmaku-preview-play-layer")
            .absolute(0.0, 0.0)
            .w_full()
            .h(height)
            .center()
            .opacity(if playing { 0.0 } else { 1.0 })
            .transition(Transition::opacity())
            .transition_motion(ease_tween(0.2), ease_tween(0.2))
            .child(button),
    )
}

fn knob_row(label: &str, readout: String, control: El, t: &tok::Theme) -> El {
    row()
        .w_full()
        .h(36.0)
        .items_center()
        .gap(8.0)
        .child(
            el().w(150.0).shrink().child(
                text(label.to_owned())
                    .font(TextStyle::new(13.0, 400.0))
                    .color(t.text),
            ),
        )
        .child(control.grow(1.0).min_w(0.0))
        .child(
            text(readout)
                .w(78.0)
                .shrink()
                .font(TextStyle::new(12.0, 400.0))
                .color(t.text_secondary)
                .align(Align::End),
        )
}

#[allow(clippy::too_many_arguments)]
fn knob_slider(
    key: &'static str,
    label: &'static str,
    readout: String,
    value: f64,
    min: f64,
    max: f64,
    step: f64,
    t: &tok::Theme,
    dark: bool,
    setter: LookSetter,
) -> El {
    let fraction = ((value - min) / (max - min)).clamp(0.0, 1.0) as f32;
    let prim = primary(dark);
    let off = t.control_track;
    let control = canvas_with(move |size, _| {
        let (w, h) = (size[0].max(1.0), size[1].max(1.0));
        let cy = h * 0.5;
        let r = 7.0f32;
        let track_h = 3.0f32;
        let x0 = r;
        let x1 = (w - r).max(r + 0.001);
        let track_w = x1 - x0;
        let active = track_w * fraction;
        let mut shape = Shape::new().rounded_rect(
            [x0, cy - track_h / 2.0, track_w, track_h],
            track_h / 2.0,
            off,
        );
        if active > 0.0 {
            shape = shape.rounded_rect(
                [x0, cy - track_h / 2.0, active.max(track_h), track_h],
                track_h / 2.0,
                prim,
            );
        }
        shape.fill(circle_points(x0 + active, cy, r), prim)
    })
    .key(key)
    .role("slider")
    .label(label.to_owned())
    .range_value(value, min, max)
    .range_step(step)
    .a11y_value(readout.clone())
    .focusable(true)
    .keyboard_focus_only()
    .cursor(rune::Cursor::Pointer)
    .grow(1.0)
    .min_w(0.0)
    .h(24.0)
    .on_step(move |s: &mut State, steps: i32, tx: &mut Tx| {
        let now = snap(value, min, max, step);
        setter(
            s,
            snap(now + f64::from(steps) * step, min, max, step),
            tx,
        );
    })
    .on_set_value(move |s: &mut State, v: f64, tx: &mut Tx| {
        setter(s, snap(v, min, max, step), tx);
    })
    .on_drag(move |s: &mut State, drag: &mut Drag, tx: &mut Tx| {
        if !matches!(drag.phase, Phase::Down | Phase::Move) || drag.w <= 0.0 {
            return;
        }
        let inner = (drag.w - 14.0).max(1.0);
        let frac = f64::from(((drag.x - 7.0) / inner).clamp(0.0, 1.0));
        setter(s, snap(min + frac * (max - min), min, max, step), tx);
    });
    knob_row(label, readout, control, t)
}

fn band_knob(d: &DanmakuStyle, t: &tok::Theme, dark: bool) -> El {
    let top = d.band_top as f32;
    let bottom = d.band_bottom as f32;
    let readout = format!(
        "{}–{} %",
        (d.band_top * 100.0).round() as i32,
        (d.band_bottom * 100.0).round() as i32
    );
    let prim = primary(dark);
    let off = t.control_track;
    let control = canvas_with(move |size, _| {
        let (w, h) = (size[0].max(1.0), size[1].max(1.0));
        let cy = h * 0.5;
        let r = 7.0f32;
        let track_h = 3.0f32;
        let x0 = r;
        let x1 = (w - r).max(r + 0.001);
        let track_w = x1 - x0;
        let x_top = x0 + track_w * (top / 0.9).clamp(0.0, 1.0);
        let x_bottom = x0 + track_w * (bottom / 0.9).clamp(0.0, 1.0);
        let mut shape = Shape::new().rounded_rect(
            [x0, cy - track_h / 2.0, track_w, track_h],
            track_h / 2.0,
            off,
        );
        shape = shape.rounded_rect(
            [
                x_top,
                cy - track_h / 2.0,
                (x_bottom - x_top).max(track_h),
                track_h,
            ],
            track_h / 2.0,
            prim,
        );
        shape
            .fill(circle_points(x_top, cy, r), prim)
            .fill(circle_points(x_bottom, cy, r), prim)
    })
    .key("danmaku-band")
    .role("slider")
    .label("Lanes".to_owned())
    .a11y_value(readout.clone())
    .focusable(true)
    .keyboard_focus_only()
    .cursor(rune::Cursor::Pointer)
    .grow(1.0)
    .min_w(0.0)
    .h(24.0)
    .on_step(|s: &mut State, steps: i32, tx: &mut Tx| {
        let mut style = s.danmaku.preview.style_for(&s.settings.danmaku_style);
        let delta = f64::from(steps) * 0.05;
        if s.danmaku.preview.band_thumb_bottom {
            style.band_bottom = ((style.band_bottom + delta)
                .clamp(style.band_top + 0.05, 0.9)
                * 100.0)
                .round()
                / 100.0;
        } else {
            style.band_top = ((style.band_top + delta)
                .clamp(0.0, style.band_bottom - 0.05)
                * 100.0)
                .round()
                / 100.0;
        }
        s.set_danmaku_look(style, tx.clock());
    })
    .on_drag(|s: &mut State, drag: &mut Drag, tx: &mut Tx| {
        if !matches!(drag.phase, Phase::Down | Phase::Move) || drag.w <= 0.0 {
            return;
        }
        let inner = (drag.w - 14.0).max(1.0);
        let frac = f64::from(((drag.x - 7.0) / inner).clamp(0.0, 1.0));
        let v = (frac * 0.9 * 100.0).round() / 100.0;
        let mut style = s.danmaku.preview.style_for(&s.settings.danmaku_style);
        if matches!(drag.phase, Phase::Down) {
            s.danmaku.preview.band_thumb_bottom =
                (v - style.band_bottom).abs() < (v - style.band_top).abs();
        }
        if s.danmaku.preview.band_thumb_bottom {
            style.band_bottom = v.clamp(style.band_top + 0.05, 0.9);
        } else {
            style.band_top = v.clamp(0.0, style.band_bottom - 0.05);
        }
        s.set_danmaku_look(style, tx.clock());
    });
    knob_row("Lanes", readout, control, t)
}

fn toggle_knob(
    key: &'static str,
    label: &'static str,
    on: bool,
    t: &tok::Theme,
    dark: bool,
    toggle: fn(&mut DanmakuStyle),
) -> El {
    let control = el()
        .key(key)
        .role("switch")
        .label(label.to_owned())
        .checked(on)
        .focusable(true)
        .w(44.0)
        .h(24.0)
        .radius(12.0)
        .fill(if on { primary(dark) } else { t.control_track })
        .cursor(rune::Cursor::Pointer)
        .hover(ix::HOVER)
        .pressable()
        .on_press(move |s: &mut State, tx: &mut Tx| {
            let mut style = s.danmaku.preview.style_for(&s.settings.danmaku_style);
            toggle(&mut style);
            s.set_danmaku_look(style, tx.clock());
        })
        .child(
            el().absolute(if on { 23.0 } else { 3.0 }, 3.0)
                .size(18.0, 18.0)
                .radius(9.0)
                .fill(Color::WHITE)
                .a11y_hidden(),
        );
    row()
        .w_full()
        .h(38.0)
        .items_center()
        .child(
            el().grow(1.0).child(
                text(label.to_owned())
                    .font(TextStyle::new(13.0, 400.0))
                    .color(t.text),
            ),
        )
        .child(control)
}

fn reset_row(is_default: bool, t: &tok::Theme, dark: bool) -> El {
    let color = if is_default {
        t.text_secondary.alpha(0.5)
    } else {
        primary(dark)
    };
    let mut button = el()
        .key("danmaku-reset")
        .role("button")
        .label("Reset look".to_owned())
        .focusable(!is_default)
        .disabled(is_default)
        .px(12.0)
        .py(8.0)
        .radius(999.0)
        .fill(Color::TRANSPARENT)
        .child(
            row()
                .items_center()
                .gap(6.0)
                .child(icon_text(glyphs::REFRESH, 18.0, color))
                .child(
                    text("Reset look".to_owned())
                        .font(TextStyle::new(14.0, 500.0))
                        .color(color),
                ),
        );
    if !is_default {
        button = button
            .cursor(rune::Cursor::Pointer)
            .hover(ix::HOVER)
            .pressable()
            .on_press(|s: &mut State, tx: &mut Tx| {
                s.set_danmaku_look(DanmakuStyle::default(), tx.clock());
            });
    }
    row().w_full().justify_end().child(button)
}

fn weight_name(weight: i64) -> Option<&'static str> {
    match weight {
        400 => Some("Regular"),
        500 => Some("Medium"),
        600 => Some("Semibold"),
        700 => Some("Bold"),
        800 => Some("Extra bold"),
        900 => Some("Black"),
        _ => None,
    }
}

fn outline_readout(outline: f64) -> String {
    if outline < 0.05 {
        "none".to_owned()
    } else {
        format!("{outline:.1} px")
    }
}

pub(crate) fn controls(s: &State, t: &tok::Theme, dark: bool) -> El {
    let d = s.danmaku.preview.style_for(&s.settings.danmaku_style);
    let limits = DanmakuStyleLimits::CROSS_SECS;
    let mut out = col().key("danmaku-knobs").w_full();
    out = out.child(el().h(6.0).a11y_hidden());
    out = out.child(preview_strip(s, t, dark, &d));
    out = out.child(el().h(6.0).a11y_hidden());
    out = out
        .child(knob_slider(
            "danmaku-cross",
            "Crossing time",
            format!("{:.1} s", d.cross_secs),
            d.cross_secs,
            limits.0,
            limits.1,
            0.1,
            t,
            dark,
            |s, v, tx| {
                let mut style = s.danmaku.preview.style_for(&s.settings.danmaku_style);
                style.cross_secs = v;
                s.set_danmaku_look(style, tx.clock());
            },
        ))
        .child(knob_slider(
            "danmaku-cap",
            "At once",
            format!("{} lines", d.max_on_screen),
            d.max_on_screen as f64,
            DanmakuStyleLimits::MAX_ON_SCREEN.0 as f64,
            DanmakuStyleLimits::MAX_ON_SCREEN.1 as f64,
            1.0,
            t,
            dark,
            |s, v, tx| {
                let mut style = s.danmaku.preview.style_for(&s.settings.danmaku_style);
                style.max_on_screen = v.round() as i64;
                s.set_danmaku_look(style, tx.clock());
            },
        ))
        .child(band_knob(&d, t, dark))
        .child(knob_slider(
            "danmaku-opacity",
            "Opacity",
            format!("{} %", (d.opacity * 100.0).round() as i32),
            d.opacity,
            DanmakuStyleLimits::OPACITY.0,
            DanmakuStyleLimits::OPACITY.1,
            0.01,
            t,
            dark,
            |s, v, tx| {
                let mut style = s.danmaku.preview.style_for(&s.settings.danmaku_style);
                style.opacity = v;
                s.set_danmaku_look(style, tx.clock());
            },
        ))
        .child(knob_slider(
            "danmaku-size",
            "Size",
            format!("×{:.2}", d.size),
            d.size,
            DanmakuStyleLimits::SIZE.0,
            DanmakuStyleLimits::SIZE.1,
            0.01,
            t,
            dark,
            |s, v, tx| {
                let mut style = s.danmaku.preview.style_for(&s.settings.danmaku_style);
                style.size = v;
                s.set_danmaku_look(style, tx.clock());
            },
        ))
        .child(knob_slider(
            "danmaku-weight",
            "Boldness",
            weight_name(d.weight)
                .map(str::to_owned)
                .unwrap_or_else(|| d.weight.to_string()),
            d.weight as f64,
            DanmakuStyleLimits::WEIGHT.0 as f64,
            DanmakuStyleLimits::WEIGHT.1 as f64,
            100.0,
            t,
            dark,
            |s, v, tx| {
                let mut style = s.danmaku.preview.style_for(&s.settings.danmaku_style);
                style.weight = ((v / 100.0).round() as i64 * 100).clamp(400, 900);
                s.set_danmaku_look(style, tx.clock());
            },
        ))
        .child(knob_slider(
            "danmaku-outline",
            "Outline",
            outline_readout(d.outline),
            d.outline,
            DanmakuStyleLimits::OUTLINE.0,
            DanmakuStyleLimits::OUTLINE.1,
            0.1,
            t,
            dark,
            |s, v, tx| {
                let mut style = s.danmaku.preview.style_for(&s.settings.danmaku_style);
                style.outline = v;
                s.set_danmaku_look(style, tx.clock());
            },
        ))
        .child(toggle_knob(
            "danmaku-avatars",
            "Avatars before the lines",
            d.avatars,
            t,
            dark,
            |style| style.avatars = !style.avatars,
        ))
        .child(toggle_knob(
            "danmaku-own",
            "Frame my own lines",
            d.highlight_own,
            t,
            dark,
            |style| style.highlight_own = !style.highlight_own,
        ))
        .child(reset_row(d == DanmakuStyle::default(), t, dark));
    out = out.child(el().h(4.0).a11y_hidden());
    out
}
