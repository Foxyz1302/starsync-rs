//! Standard skin, following Flutter's standard_controls.dart and the
//! poland4000 player. The model and seek handlers are shared with Minimal.
use super::*;
use crate::view::interaction::PressFeedback;

pub(super) fn clock(s: &State, scale: f32) -> El {
    let tip = if s.is_live() {
        if s.behind_live() {
            "How far everyone is behind live"
        } else {
            "Everyone sees the same moment"
        }
    } else {
        "Elapsed / remaining (click to switch)"
    };
    let mut clock = row().items_center().gap(7.).h(40. * scale).px(8. * scale).help(tip);
    let font = TextStyle::new(15. * scale, 500.);
    if s.is_live() {
        let behind = s.live_behind_cached;
        if behind < starsync_core::AT_LIVE_SECS {
            clock = clock.child(
                el().key("live-dot")
                    .size(7., 7.)
                    .radius(4.)
                    .fill(Color::srgba(0xE53935FF)),
            );
        }
        return clock.child(
            text(starsync_core::live_time_text(behind))
                .key("live-time")
                .font(font)
                .color(WHITE),
        );
    }
    let position = s.scrub_pos.unwrap_or_else(|| s.display_position());
    let duration = s.effective_duration();
    let label = if s.settings.time_remaining && duration > 0. {
        format!("-{}", fmt_time((duration - position).max(0.)))
    } else {
        format!("{} / {}", fmt_time(position), fmt_time(duration))
    };
    clock
        .key("standard-clock")
        .label(format!("{label} · Toggle remaining time"))
        .role("button")
        .cursor(rune::Cursor::Pointer)
        .hover(crate::view::interaction::HOVER)
        .focusable(true)
        .keyboard_focus_only()
        .pressable()
        .on_press(|s: &mut State| s.toggle_time_remaining())
        .child(text(label).font(font).color(WHITE))
}

/// Keep all enabled actions accessible in a narrow window. Hide the
/// horizontal volume slider first, then reduce button spacing and size.
pub(super) fn metrics(s: &State, width: f32) -> (f32, bool) {
    use starsync_core::settings_schema::OptionalControl::*;
    let shown = |key| !s.settings.hidden_controls.contains(&key);
    let count = 4
        + usize::from(s.previous_label().is_some())
        + usize::from(s.next_label().is_some())
        + 2 * usize::from(!s.is_live() && shown(Chapters) && !s.marked_chapters().is_empty())
        + usize::from(shown(Audio))
        + usize::from(shown(Subtitles))
        + usize::from(s.sync.is_some() && shown(Chat));
    let available = (width - 32.).max(1.);
    let required = count as f32 * 48.
        + if s.is_live() { 112. } else { 178. }
        + if s.behind_live() { 112. } else { 0. };
    let scale = s
        .settings
        .controls_size
        .scale()
        .min((available / required).max(0.45));
    (scale, available >= required * scale + 92.)
}

pub(super) fn buttons(left: Vec<El>, right: Vec<El>, scale: f32) -> El {
    let mut bar = row()
        .key("standard-buttons")
        .w_full()
        .h(56. * scale)
        .px(8.)
        .items_center();
    for child in left.into_iter().chain([el().grow(1.)]).chain(right) {
        bar = bar.child(child)
    }
    bar
}

pub(super) fn bar(s: &State, dark: bool, width: f32) -> El {
    let scale = s.settings.controls_size.scale();
    col()
        .key("standard-transport")
        .w_full()
        .pt(24. * scale)
        .linear_gradient(
            0.,
            [(0., Color::BLACK.alpha(0.82)), (1., Color::TRANSPARENT)],
        )
        .child(el().w_full().px(16.).child(timeline(s, dark, true)))
        .child(bottom_buttons(s, dark, width))
}

pub(super) fn progress(s: &State, dark: bool) -> El {
    let d = s.effective_duration();
    let frac = if d > 0. {
        (s.display_position() / d).clamp(0., 1.) as f32
    } else {
        0.
    };
    row()
        .key("progress-line-standard")
        .w_full()
        .h(2.)
        .a11y_hidden()
        .child(el().grow(frac).h_full().fill(primary(dark)))
        .child(el().grow(1. - frac))
}

pub(super) fn seek(s: &State, accent: Color, model: BarModel) -> El {
    let duration = model.duration;
    if duration <= 0. {
        return el().w_full().h_full().a11y_hidden();
    }
    let pos = s.scrub_pos.unwrap_or(model.position);
    let cached =
        starsync_core::cached_spans(&model.cached, model.position, model.buffered_end, duration);
    let dragging = s.scrub_pos.is_some() || s.live_scrub.is_some();
    let hover = s.timeline_hover;
    let active = hover.is_some() || dragging;
    // Dart ChapterSeekBar (standard/seek_bar.dart): the track grows
    // 3 -> 5 while active, hover lights the prefix up to the pointer
    // (not while dragging), chapter marks are 8 px diamonds, and the
    // 12 px played thumb only draws while active. Sizes are logical
    // (not controls-size scaled), matching Dart.
    canvas_with(move |size, _| {
        let (w, y) = (size[0], size[1] * 0.5);
        let x = |at: f64| w * (at / duration).clamp(0., 1.) as f32;
        let h = if active { 5. } else { 3. };
        let white24 = WHITE.alpha(0.24);
        let mut shape = Shape::new().line([0., y], [w, y], h, rune::LineCap::Butt, white24);
        for &(a, b) in &cached {
            shape = shape.line(
                [x(a), y],
                [x(b), y],
                h,
                rune::LineCap::Butt,
                white24,
            );
        }
        if let Some(f) = hover {
            if !dragging {
                let hx = w * f.clamp(0., 1.);
                shape = shape.line([0., y], [hx, y], h, rune::LineCap::Butt, white24);
            }
        }
        let played = x(pos);
        shape = shape.line([0., y], [played, y], h, rune::LineCap::Butt, accent);
        for &c in &model.chapter_fracs {
            if c > 0. && c < 1. {
                let cx = w * c;
                let diamond = |r: f32| {
                    vec![[cx, y - r], [cx + r, y], [cx, y + r], [cx - r, y]]
                };
                shape = shape
                    .fill(diamond(4.6), Color::BLACK.alpha(0.54))
                    .fill(diamond(3.95), WHITE);
            }
        }
        if active {
            shape = shape.fill(circle_points(played, y, 6.), accent);
        }
        shape
    })
    .w_full()
    .h_full()
    .a11y_hidden()
}
