//! The session screen's player area (replaced wholesale by the
//! session-UI slice's next commit; this keeps the spike transport).

use rune::tok::{self, type_};
use rune::{Cx, El, SurfaceFit, col, el, row, text};

use crate::state::{State, adjust_volume, seek_by, toggle_mute, toggle_play};

fn transport_button(key: &'static str, label: &str, a11y: &str, t: &tok::Theme) -> El {
    el().key(key)
        .role("button")
        .label(a11y.to_owned())
        .focusable(true)
        .px(12.0)
        .py(6.0)
        .radius(8.0)
        .fill(t.control_track)
        .cursor(rune::Cursor::Pointer)
        .child(text(label.to_owned()).font(type_::LABEL).color(t.text))
}

pub(crate) fn session_view(s: &State, _cx: &mut Cx<State>) -> El {
    let t = tok::theme(true);
    let media: El = match &s.session {
        Some(session) if session.has_frame() => {
            if let Some(surface) = session.surface() {
                el()
                    .key("video")
                    .w_full()
                    .h_full()
                    .native_surface(surface, SurfaceFit::Fit)
            } else if let Some(pixels) = session.pixels() {
                el()
                    .key("video")
                    .w_full()
                    .h_full()
                    .pixels_fit(pixels, SurfaceFit::Fit)
            } else {
                text("loading…")
                    .font(type_::BODY)
                    .color(t.text_secondary)
            }
        }
        Some(_) => text("loading…")
            .font(type_::BODY)
            .color(t.text_secondary),
        None => text("pass a video file as argument")
            .font(type_::BODY)
            .color(t.text_secondary),
    };
    let video_area = col()
        .key("video-area")
        .w_full()
        .grow(1.0)
        .center()
        .radius(10.0)
        .fill(t.card)
        .on_layout(|s: &mut State, r: [f32; 4]| {
            s.video_size = (r[2], r[3]);
        })
        .child(media);
    let play_toggle = transport_button(
        "play-toggle",
        if s.paused { "Play" } else { "Pause" },
        "Play or pause",
        &t,
    )
    .on_press(|s: &mut State| toggle_play(s));
    let transport = row()
        .key("transport")
        .w_full()
        .gap(8.0)
        .items_center()
        .child(
            transport_button("seek-back", "-10s", "Seek back 10 seconds", &t)
                .on_press(|s: &mut State| seek_by(s, -10.0)),
        )
        .child(play_toggle)
        .child(
            transport_button("seek-forward", "+10s", "Seek forward 10 seconds", &t)
                .on_press(|s: &mut State| seek_by(s, 10.0)),
        )
        .child(
            text(format!("vol {:.0}", s.volume))
                .key("volume-label")
                .font(type_::LABEL)
                .color(t.text_secondary),
        )
        .child(
            transport_button("volume-down", "-", "Volume down", &t)
                .on_press(|s: &mut State| adjust_volume(s, -10.0)),
        )
        .child(
            transport_button("volume-up", "+", "Volume up", &t)
                .on_press(|s: &mut State| adjust_volume(s, 10.0)),
        )
        .child(
            transport_button(
                "mute-toggle",
                if s.muted { "Unmute" } else { "Mute" },
                "Mute or unmute",
                &t,
            )
            .on_press(|s: &mut State| toggle_mute(s)),
        );
    let status = text(s.status.clone())
        .key("player-status")
        .font(type_::LABEL)
        .color(t.text_secondary);
    col()
        .w_full()
        .h_full()
        .fill(t.bg)
        .padding(12.0)
        .gap(8.0)
        .child(video_area)
        .child(transport)
        .child(status)
}
