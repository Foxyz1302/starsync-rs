use super::{DanmakuStyle, State};
use rune::{Color, El, TextStyle, col, el, row, text, tok};

pub(crate) fn view(s: &State) -> Option<El> {
    let o = &s.danmaku;
    if !s.flies() || o.lanes.flights.is_empty() {
        return None;
    }
    let mut layer = el()
        .key("danmaku")
        .absolute(0., 0.)
        .w_full()
        .h_full()
        .clip_rounded(0.)
        .a11y_hidden();
    let style = &o.style;
    let font = o.font();
    let alpha = style.opacity as f32;
    let edge = style.outline as f32;
    let label = |body: &str, color: Color| {
        let mut label = text(body.to_owned())
            .font(TextStyle::new(font, style.weight as f32))
            .color(color.alpha(alpha));
        if edge > 0. {
            for (x, y) in [(edge, 0.), (-edge, 0.), (0., edge), (0., -edge)] {
                label = label.text_shadow(x, y, 0., Color::BLACK.alpha(alpha));
            }
        }
        label
    };
    for f in &o.lanes.flights {
        let l = &f.item;
        let y = style.band_top as f32 * o.size.1 + f.lane as f32 * o.height();
        let mut line = row()
            .key(format!("danmaku-{}", f.key))
            .absolute(f.x(s.ui_clock as f32, o.size.0), y)
            .h(o.height())
            .items_center()
            .pl(font * 0.4)
            .pr(font * 0.4);
        if style.highlight_own && l.own {
            line = line
                .radius(font)
                .fill(l.tint.alpha(alpha * 0.14))
                .border(1.2, l.tint.alpha(alpha * 0.85));
        }
        if !l.prefix.is_empty() {
            if style.avatars {
                let mut av = el()
                    .size(font * 1.15, font * 1.15)
                    .radius(font)
                    .clip_rounded(font)
                    .fill(l.tint.alpha(alpha))
                    .center();
                if let Some(pic) = l.avatar.as_ref().and_then(|h| s.member_avatar(h)) {
                    av = av.child(
                        el().w_full()
                            .h_full()
                            .pixels_fit(pic.pixels(), rune::SurfaceFit::Fill),
                    );
                } else {
                    av = av.child(
                        text(l.prefix.chars().next().unwrap_or('?').to_string())
                            .font(TextStyle::new(font * 0.7, 600.))
                            .color(Color::BLACK.alpha(alpha)),
                    );
                }
                line = line.child(av).child(el().w(font * 0.3));
            }
            line = line.child(label(&l.prefix, l.tint));
        }
        layer = layer.child(line.child(label(&l.body, Color::WHITE)));
    }
    Some(layer)
}

pub fn controls(s: &State, t: &tok::Theme, dark: bool) -> El {
    use crate::view::settings::{action_button, slider_row, switch_row};
    let d = DanmakuStyle::read(&s.settings.danmaku_style);
    let mut out = col().w_full();
    macro_rules! slider {
        ($key:literal,$label:literal,$field:ident,$min:expr,$max:expr,$step:expr) => {
            out = out.child(slider_row(
                concat!("danmaku-", $key),
                $label,
                "",
                format!("{}", d.$field),
                None,
                d.$field as f64,
                $min,
                $max,
                $step,
                t,
                dark,
                |s, v, _| {
                    let mut style = DanmakuStyle::read(&s.settings.danmaku_style);
                    style.$field = ((v * 100.).round() / 100.) as _;
                    // Moving either edge can push the other to maintain the minimum band.
                    if style.band_bottom - style.band_top + f64::EPSILON < 0.05 {
                        if $key == "top" {
                            style.band_bottom = (style.band_top * 100. + 5.).round() / 100.;
                        } else {
                            style.band_top = (style.band_bottom * 100. - 5.).round() / 100.;
                        }
                    }
                    s.settings.set_danmaku_style(style);
                },
            ));
        };
    }
    slider!("time", "Crossing time (seconds)", cross_secs, 4., 16., 1.);
    slider!("cap", "Maximum lines", max_on_screen, 1., 40., 1.);
    slider!("top", "Top of band", band_top, 0., 0.85, 0.05);
    slider!("bottom", "Bottom of band", band_bottom, 0.05, 0.9, 0.05);
    slider!("opacity", "Opacity", opacity, 0.3, 1., 0.05);
    slider!("size", "Text scale", size, 0.6, 1.8, 0.1);
    slider!("weight", "Font weight", weight, 400., 900., 100.);
    slider!("outline", "Outline", outline, 0., 4., 0.2);
    out.child(switch_row(
        "danmaku-highlight",
        "Highlight my messages",
        "",
        d.highlight_own,
        t,
        dark,
        |s, _| {
            let mut style = DanmakuStyle::read(&s.settings.danmaku_style);
            style.highlight_own = !style.highlight_own;
            s.settings.set_danmaku_style(style);
        },
    ))
    .child(switch_row(
        "danmaku-avatars",
        "Show avatars",
        "",
        d.avatars,
        t,
        dark,
        |s, _| {
            let mut style = DanmakuStyle::read(&s.settings.danmaku_style);
            style.avatars = !style.avatars;
            s.settings.set_danmaku_style(style);
        },
    ))
    .child(action_button(
        "danmaku-reset",
        "Reset Danmaku",
        false,
        t,
        dark,
        |s, _| s.settings.set_danmaku_style(Default::default()),
    ))
}
